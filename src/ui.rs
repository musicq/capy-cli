mod clipboard;
mod input;
mod messages;
mod pointer;
mod theme;
mod toast;

use std::collections::HashMap;
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEvent,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::supports_keyboard_enhancement;
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::{DefaultTerminal, Frame};

use crate::agent::{self, AgentEvent};
use crate::llm::{self, AssistantMessage, Message, Model, StopReason, ToolCall, UserContent};
use crate::tools;
use clipboard::Clipboard;
use input::InputBox;
use messages::{MessageList, MouseResult, Role};
use pointer::Pointer;
use toast::{Toast, ToastKind};

/// ui 模块对外只暴露这一个函数
pub fn run() -> io::Result<()> {
    let mut app = App::new()?;
    ratatui::run(|terminal| {
        // 普通模式下，终端对 Enter 和 Shift+Enter 发的是同一个字节，程序分不出来。
        // 支持 kitty 键盘协议的终端（kitty、Ghostty、WezTerm、新版 iTerm2 等）可以打开
        // “消歧义”模式，这样 Shift+Enter 才会带上 SHIFT。退出前要关掉，把终端恢复原样
        let enhanced = supports_keyboard_enhancement().unwrap_or(false);
        if enhanced {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        // 让终端把鼠标事件（包括滚轮）发给我们，而不是自己处理。
        // 副作用：终端原生的拖动选中被接管，Zed 里按住 Shift 拖动才能选中文字
        execute!(io::stdout(), EnableMouseCapture)?;
        // 不开的话，粘贴进来的文字就是一串普通按键，里面的换行会被当成 Enter 直接发送。
        // 打开 bracketed paste 后，终端会把整段粘贴包在一对标记里，crossterm 收到的是一个
        // Event::Paste(整段文字)
        execute!(io::stdout(), EnableBracketedPaste)?;

        let result = app.run(terminal);

        // 指针形状也要交还给终端
        Pointer::Reset.apply()?;
        execute!(io::stdout(), DisableBracketedPaste)?;
        execute!(io::stdout(), DisableMouseCapture)?;
        if enhanced {
            execute!(io::stdout(), PopKeyboardEnhancementFlags)?;
        }
        result
    })
}

struct App {
    messages: MessageList,
    input: InputBox,
    /// 当前请求终端显示的鼠标指针，只在变化时才重新发送
    pointer: Pointer,
    clipboard: Clipboard,
    /// 右上角弹出的通知（“已复制”）
    toast: Toast,
    exit: bool,

    /// 发给模型的对话历史。和 messages（屏幕上显示的）分开存：
    /// 屏幕上可能有错误提示、/md 样例这些不该发给模型的东西
    history: Vec<Message>,
    /// 当前用的模型。换模型只要换这一项，其他代码都不用动
    model: &'static Model,
    /// tokio 运行时：网络请求是 async 的，要在它上面跑。
    /// UI 循环本身还是同步的，只是把请求交给它在后台线程执行
    runtime: tokio::runtime::Runtime,
    /// agent 在后台任务里跑，通过这个 channel 把发生的事告诉 UI 循环
    events_tx: Sender<AgentEvent>,
    events_rx: Receiver<AgentEvent>,
    /// agent 正在跑一个回合
    waiting: bool,
    /// 最后一条消息是“思考中…”占位，回复到了要换掉
    placeholder: bool,
    /// 还没出结果的工具调用：调用 id → (这次调用在消息区的位置, 调用本身)
    running_tools: HashMap<String, (usize, ToolCall)>,
}

impl App {
    fn new() -> io::Result<Self> {
        let (events_tx, events_rx) = mpsc::channel();
        Ok(App {
            messages: MessageList::default(),
            input: InputBox::default(),
            pointer: Pointer::default(),
            clipboard: Clipboard::default(),
            toast: Toast::default(),
            exit: false,
            history: Vec::new(),
            model: llm::find(llm::DEFAULT_MODEL).expect("默认模型应该在模型表里"),
            runtime: tokio::runtime::Runtime::new()?,
            events_tx,
            events_rx,
            waiting: false,
            placeholder: false,
            running_tools: HashMap::new(),
        })
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.exit {
            // 拖选到边上时的自动滚动是按时间走的：每一轮先看看到点没有。
            // 放在这里而不是只在“等事件超时”时做，是因为鼠标一直在动的话事件不断，永远等不到超时
            self.messages.on_tick();
            self.receive_events();
            terminal.draw(|frame| self.render(frame))?;

            // 有定时要做的事（提示到点要消失、自动滚动），就最多等到那个时候：
            // 等不到事件就回到循环开头。没有的话就一直等下一个事件
            if let Some(timeout) = self.next_wakeup()
                && !event::poll(timeout)?
            {
                continue;
            }

            // 现在有键盘和鼠标两种事件，用 match 分开处理
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                Event::Mouse(mouse) => self.on_mouse(mouse)?,
                Event::Paste(text) => self.input.paste(&text),
                _ => {}
            }
        }
        Ok(())
    }

    /// 最多再等多久就要醒来重画。None = 没有定时的事，一直等事件
    fn next_wakeup(&self) -> Option<Duration> {
        // 等回复时每 50ms 醒来看一眼 channel 里有没有回复。
        // 这是最简单的做法；以后换成 tokio 的 select!，回复一到就能马上被唤醒
        let waiting = self.waiting.then_some(Duration::from_millis(50));
        [self.toast.next_frame(), self.messages.next_tick(), waiting]
            .into_iter()
            .flatten()
            .min()
    }

    fn on_key(&mut self, key: KeyEvent) {
        match key.code {
            // raw mode 下终端不会把 Ctrl+C 变成中断信号，它就是一个普通按键：c + CONTROL
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.exit = true,
            // 消息区翻页。TextArea 默认也用 PageUp/PageDown 滚它自己，这里先截下来
            KeyCode::PageUp => self.messages.page_up(),
            KeyCode::PageDown => self.messages.page_down(),
            // 其他按键都交给输入框自己处理
            _ => {
                if let Some(text) = self.input.handle_key(key) {
                    self.send(text);
                }
            }
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        // 两个组件都要看到每个鼠标事件（各自更新悬停状态），所以分开调用，
        // 不写成 a || b —— 那样 a 返回 true 时 b 就不会被调用了
        let used_by_input = self.input.handle_mouse(mouse);
        let used_by_messages = match self.messages.handle_mouse(mouse) {
            MouseResult::Ignored => false,
            MouseResult::Handled => true,
            MouseResult::Copy(text) => {
                self.copy(&text);
                true
            }
        };

        if !used_by_input && !used_by_messages {
            // 滚轮一格滚 3 行。输入框上的滚轮已经被输入框自己用掉了，剩下的都滚消息区
            match mouse.kind {
                MouseEventKind::ScrollUp => self.messages.scroll_up_by(3),
                MouseEventKind::ScrollDown => self.messages.scroll_down_by(3),
                _ => {}
            }
        }

        self.update_pointer(Position::new(mouse.column, mouse.row))
    }

    /// 根据鼠标位置和拖动状态决定指针形状。拖动中优先，鼠标移出区域也保持
    fn update_pointer(&mut self, pos: Position) -> io::Result<()> {
        let wanted = if self.input.is_resizing() || self.input.on_top_border(pos) {
            Pointer::ResizeVertical
        } else if self.messages.is_dragging() || self.messages.on_scrollbar(pos) {
            Pointer::Arrow
        } else {
            Pointer::Text
        };
        // 鼠标每动一下都会来一个事件，只有形状变了才发转义序列
        if wanted != self.pointer {
            wanted.apply()?;
            self.pointer = wanted;
        }
        Ok(())
    }

    /// 复制到剪贴板，并在右下角提示一下结果
    fn copy(&mut self, text: &str) {
        match self.clipboard.copy(text) {
            Ok(()) => self.toast.show(ToastKind::Success, "已复制"),
            Err(_) => self.toast.show(ToastKind::Error, "复制失败"),
        }
    }

    /// 发送一条用户消息：记进历史，在后台请求模型
    fn send(&mut self, text: String) {
        // 上一条还没回来就先不发：把文字放回输入框，免得丢掉
        if self.waiting {
            self.input.paste(&text);
            self.toast.show(ToastKind::Error, "等这条回复完再发");
            return;
        }
        // /md 是本地命令，显示 markdown 样例，不发给模型
        if text.trim() == "/md" {
            self.messages.push(Role::User, text);
            self.messages
                .push(Role::Assistant, MARKDOWN_DEMO.to_string());
            return;
        }

        self.messages.push(Role::User, text.clone());
        self.history
            .push(Message::User(vec![UserContent::Text(text)]));
        self.waiting = true;

        // 后台任务要拿走自己的一份数据（'static）：历史复制一份，Sender 也复制一份。
        // model 是 &'static，直接带进去就行
        self.runtime.spawn(agent::run_turn(
            self.model,
            self.history.clone(),
            self.events_tx.clone(),
        ));
    }

    /// 看看 agent 有没有新消息。try_recv 不会阻塞：没有就马上返回
    fn receive_events(&mut self) {
        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                AgentEvent::RequestStart => {
                    // 先放一条占位的回复，回复到了再替换掉
                    self.messages.push(Role::Assistant, "思考中…".to_string());
                    self.placeholder = true;
                }
                AgentEvent::Reply(reply) => self.show_reply(reply),
                AgentEvent::ToolResult(result) => {
                    if let Some((index, call)) = self.running_tools.remove(&result.call_id) {
                        let summary = tools::summarize(&call, &result);
                        self.messages
                            .set_text(index, format!("{}\n{summary}", tools::describe(&call)));
                    }
                    self.history.push(Message::ToolResult(result));
                }
                AgentEvent::Error(e) => self.show_assistant(format!("⚠ 请求失败：{e}")),
                AgentEvent::Done => {
                    self.waiting = false;
                    self.running_tools.clear();
                }
            }
        }
    }

    /// 模型的一条回复：文字换掉占位，每个工具调用单独一条
    fn show_reply(&mut self, reply: AssistantMessage) {
        let mut text = reply.text();
        if let Some(notice) = stop_notice(&reply.stop) {
            text.push_str(&format!("\n\n⚠ {notice}"));
        }
        if text.is_empty() {
            // 只调用工具、不说话：占位直接去掉
            if self.placeholder {
                self.messages.pop();
                self.placeholder = false;
            }
        } else {
            self.show_assistant(text);
        }

        for call in reply.tool_calls() {
            let index = self.messages.push(Role::Tool, tools::describe(call));
            self.running_tools
                .insert(call.id.clone(), (index, call.clone()));
        }
        // 历史里存完整的回复（包括思考），下次请求要原样传回去
        self.history.push(Message::Assistant(reply));
    }

    /// 显示一条助手的话：有占位就换掉占位，没有就新加一条
    fn show_assistant(&mut self, text: String) {
        if self.placeholder {
            self.messages.replace_last(text);
            self.placeholder = false;
        } else {
            self.messages.push(Role::Assistant, text);
        }
    }

    // &mut self：消息区画的时候要修正自己的滚动位置
    fn render(&mut self, frame: &mut Frame) {
        // 输入框高度随内容变化（或被用户拖高），但至少给消息区留 3 行
        let screen = frame.area();
        let input_height = self
            .input
            .height(screen.width, screen.height.saturating_sub(3));
        let [messages_area, input_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(input_height)])
                .areas(frame.area());

        frame.render_widget(&mut self.messages, messages_area);
        frame.render_widget(&mut self.input, input_area);
        // 通知最后画，盖在所有东西上面
        frame.render_widget(&self.toast, screen);
        // 真光标只能通过 Frame 设置：输入框算坐标，这里负责放光标
        if let Some(pos) = self.input.cursor_position(input_area) {
            frame.set_cursor_position(pos);
        }
    }
}

/// 不是正常说完的话，在回复后面提示一下原因
fn stop_notice(stop: &StopReason) -> Option<String> {
    match stop {
        StopReason::EndTurn | StopReason::ToolUse => None,
        StopReason::MaxTokens => Some("回复太长，被截断了".to_string()),
        StopReason::Refusal => Some("模型拒绝回答".to_string()),
        StopReason::Other(reason) => Some(format!("回复异常结束：{reason}")),
    }
}

/// markdown 渲染效果的样例，发 /md 就显示这一份
const MARKDOWN_DEMO: &str = include_str!("ui/demo.md");
