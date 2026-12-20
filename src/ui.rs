mod approval;
mod clipboard;
mod input;
mod messages;
mod permission;
mod pointer;
mod theme;
mod toast;
mod turn;

use std::io;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEvent,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, supports_keyboard_enhancement,
};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::{DefaultTerminal, Frame};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::agent::{self, AgentEvent};
use crate::attachment::{self, Attachment};
use crate::llm::{self, Message, Model, ToolResult, UserContent};
use approval::{ApprovalPrompt, Choice};
use clipboard::Clipboard;
use input::{InputBox, Submission};
use messages::{MessageList, MouseResult, Role};
use permission::{PermissionBadge, PermissionMode};
use pointer::Pointer;
use theme::{ACCENT, MUTED};
use toast::{Toast, ToastKind};
use turn::TurnView;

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
    /// 改文件、跑命令前问不问用户
    permission: PermissionMode,
    /// 输入框下边框上的权限标签：点它切换模式，鼠标停上去显示快捷键提示
    permission_badge: PermissionBadge,
    /// tokio 运行时：网络请求是 async 的，要在它上面跑。
    /// UI 循环本身还是同步的，只是把请求交给它在后台线程执行
    runtime: tokio::runtime::Runtime,
    /// 正在跑的回合。None = 空闲，可以发新消息
    running: Option<RunningTurn>,
    /// 正在进行的回合怎么显示
    turn: TurnView,
    /// 上一次画出来的 thinking 秒数，变了才需要重画
    drawn_thinking: Option<u64>,
}

/// 一个正在后台跑的 agent 回合
struct RunningTurn {
    /// agent 通过它把发生的事告诉 UI 循环。每个回合一个新 channel：
    /// 取消时把它丢掉，被取消的任务再发什么都收不到，不会和下一回合混在一起
    events: Receiver<AgentEvent>,
    /// 后台任务的把手，abort() 可以中途停掉它
    handle: JoinHandle<()>,
    /// agent 在等用户确认
    approval: Option<Approval>,
}

/// 一个等用户回答的确认
struct Approval {
    /// 哪次工具调用
    call_id: String,
    /// 回答用的发送端
    reply: oneshot::Sender<bool>,
    /// 显示在输入框位置的面板
    prompt: ApprovalPrompt,
}

impl App {
    fn new() -> io::Result<Self> {
        Ok(App {
            messages: MessageList::default(),
            input: InputBox::default(),
            pointer: Pointer::default(),
            clipboard: Clipboard::default(),
            toast: Toast::default(),
            exit: false,
            history: Vec::new(),
            model: llm::find(llm::DEFAULT_MODEL).expect("默认模型应该在模型表里"),
            permission: PermissionMode::default(),
            permission_badge: PermissionBadge::default(),
            runtime: tokio::runtime::Runtime::new()?,
            running: None,
            turn: TurnView::default(),
            drawn_thinking: None,
        })
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        // 这一轮要不要重画。等回复时每 50ms 醒来一次，什么都没收到就不画：
        // 每画一次 ratatui 都会重新显示、移动一次光标，画得太勤光标就一直闪
        let mut redraw = true;
        while !self.exit {
            // 拖选到边上时的自动滚动是按时间走的：每一轮先看看到点没有。
            // 放在这里而不是只在“等事件超时”时做，是因为鼠标一直在动的话事件不断，永远等不到超时
            self.messages.on_tick();
            if self.receive_events() {
                redraw = true;
            }
            if redraw {
                draw(terminal, |frame| self.render(frame))?;
            }

            // 有定时要做的事（提示到点要消失、自动滚动），就最多等到那个时候：
            // 等不到事件就回到循环开头。没有的话就一直等下一个事件
            if let Some(timeout) = self.next_wakeup()
                && !event::poll(timeout)?
            {
                // 超时醒来：通知在动、正在自动滚动、thinking 的秒数变了，要画下一帧；
                // 只是来看看 agent 的话先不画
                redraw = self.toast.next_frame().is_some()
                    || self.messages.next_tick().is_some()
                    || self.turn.thinking_seconds() != self.drawn_thinking;
                continue;
            }
            redraw = true;

            // 现在有键盘和鼠标两种事件，用 match 分开处理
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                Event::Mouse(mouse) => self.on_mouse(mouse)?,
                Event::Paste(text) => self.on_paste(text),
                _ => {}
            }
        }
        Ok(())
    }

    /// 最多再等多久就要醒来重画。None = 没有定时的事，一直等事件
    fn next_wakeup(&self) -> Option<Duration> {
        // 等回复时每 50ms 醒来看一眼 channel 里有没有回复。
        // 这是最简单的做法；以后换成 tokio 的 select!，回复一到就能马上被唤醒
        let waiting = self.running.is_some().then_some(Duration::from_millis(50));
        [self.toast.next_frame(), self.messages.next_tick(), waiting]
            .into_iter()
            .flatten()
            .min()
    }

    fn on_key(&mut self, key: KeyEvent) {
        match key.code {
            // raw mode 下终端不会把 Ctrl+C 变成中断信号，它就是一个普通按键：c + CONTROL
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.exit = true,
            // Shift+Tab 切换权限模式，什么时候都能按，包括确认面板弹出来的时候。
            // crossterm 把 Shift+Tab 报成一个单独的键 BackTab
            KeyCode::BackTab => self.set_permission(self.permission.toggle()),
            // agent 在等确认时，按键都交给确认面板，不进输入框
            _ if self.is_asking() => {
                if let Some(choice) = self.approval_mut().and_then(|a| a.prompt.handle_key(key)) {
                    self.answer(choice);
                }
            }
            // Ctrl+V 贴图。终端自己处理的 ⌘V 只会把剪贴板里的文字送过来，
            // 剪贴板里是图片时终端什么都不发，只能自己问系统剪贴板
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paste_clipboard()
            }
            // 回合进行中按 Esc：取消
            KeyCode::Esc if self.running.is_some() => self.cancel(),
            // 消息区翻页。TextArea 默认也用 PageUp/PageDown 滚它自己，这里先截下来
            KeyCode::PageUp => self.messages.page_up(),
            KeyCode::PageDown => self.messages.page_down(),
            // 其他按键都交给输入框自己处理
            _ => {
                if let Some(submission) = self.input.handle_key(key) {
                    self.send(submission);
                }
            }
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        // 权限标签就在输入框下边框上：点一下切换模式，移上去会显示快捷键提示。
        // 弹出确认面板时标签没显示，区域是空的，收不到点击
        if self.permission_badge.handle_mouse(mouse) {
            self.set_permission(self.permission.toggle());
        }
        // 两个组件都要看到每个鼠标事件（各自更新悬停状态），所以分开调用，
        // 不写成 a || b —— 那样 a 返回 true 时 b 就不会被调用了
        // 确认面板盖在输入框的位置上，这时鼠标归面板，输入框不处理
        let used_by_input = if self.is_asking() {
            let choice = self
                .approval_mut()
                .and_then(|a| a.prompt.handle_mouse(mouse));
            if let Some(choice) = choice {
                self.answer(choice);
            }
            false
        } else {
            self.input.handle_mouse(mouse)
        };
        let used_by_messages = match self.messages.handle_mouse(mouse) {
            MouseResult::Ignored => false,
            MouseResult::Handled => true,
            MouseResult::Copy(text) => {
                self.copy(&text);
                true
            }
        };

        if !used_by_input && !used_by_messages {
            // 滚轮一格滚 3 行。输入框上的滚轮已经被输入框自己用掉了；
            // 停在展开的工具内容上先滚内容，滚到头了再滚整个消息区
            let pos = Position::new(mouse.column, mouse.row);
            match mouse.kind {
                MouseEventKind::ScrollUp if !self.messages.scroll_detail(pos, -3) => {
                    self.messages.scroll_up_by(3)
                }
                MouseEventKind::ScrollDown if !self.messages.scroll_detail(pos, 3) => {
                    self.messages.scroll_down_by(3)
                }
                _ => {}
            }
        }

        self.update_pointer(Position::new(mouse.column, mouse.row))
    }

    /// 根据鼠标位置和拖动状态决定指针形状。拖动中优先，鼠标移出区域也保持
    fn update_pointer(&mut self, pos: Position) -> io::Result<()> {
        let over_prompt = self
            .running
            .as_ref()
            .and_then(|r| r.approval.as_ref())
            .map(|a| a.prompt.contains(pos));
        let wanted = if let Some(over_prompt) = over_prompt {
            // 确认面板显示时输入框不在屏幕上，不看它的边框；面板上显示普通箭头
            if over_prompt || self.messages.is_dragging() || self.messages.on_scrollbar(pos) {
                Pointer::Arrow
            } else if self.messages.on_toggle(pos) {
                Pointer::Hand
            } else {
                Pointer::Text
            }
        } else if self.input.is_resizing() || self.input.on_top_border(pos) {
            Pointer::ResizeVertical
        } else if self.messages.is_dragging() || self.messages.on_scrollbar(pos) {
            Pointer::Arrow
        } else if self.messages.on_toggle(pos) || self.permission_badge.contains(pos) {
            Pointer::Hand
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

    /// 粘贴进来的文字。要是整段就是几个图片文件的路径（把文件拖进终端、
    /// 从访达复制文件），就读成图片附件；不然照普通文字贴进输入框
    fn on_paste(&mut self, text: String) {
        let paths = attachment::image_paths(&text);
        if paths.is_empty() {
            self.input.paste(&text);
            return;
        }
        for path in paths {
            match attachment::from_file(&path) {
                Ok(image) => self.attach(image),
                Err(e) => self.toast.show(ToastKind::Error, format!("{e:#}")),
            }
        }
    }

    /// Ctrl+V：先看剪贴板里有没有图片，有就挂到输入框上；没有就当文字贴。
    /// 剪贴板是系统资源，拿不到（比如通过 SSH 跑）就当里面没东西
    fn paste_clipboard(&mut self) {
        let Ok(image) = self.clipboard.image() else {
            if let Some(text) = self.clipboard.text() {
                self.on_paste(text);
            }
            return;
        };
        // arboard 给的是 RGBA 原始像素，模型要 PNG / JPEG，编码在 attachment 里做
        match attachment::from_rgba(image.width as u32, image.height as u32, &image.bytes) {
            Ok(image) => self.attach(image),
            Err(e) => self.toast.show(ToastKind::Error, format!("{e:#}")),
        }
    }

    /// 把一张图挂到输入框上，顺便说一声加上了第几张、多大
    fn attach(&mut self, image: Attachment) {
        let size = format!("{}×{}", image.width, image.height);
        let number = self.input.attach(image);
        self.toast
            .show(ToastKind::Success, format!("已添加图片 {number}（{size}）"));
    }

    /// 发送一条用户消息：记进历史，在后台请求模型
    fn send(&mut self, submission: Submission) {
        // 上一条还没回来就先不发：把文字和图片放回输入框，免得丢掉
        if self.running.is_some() {
            self.input.restore(submission);
            self.toast.show(ToastKind::Error, "等这条回复完再发");
            return;
        }
        // 模型看不懂图片：在本地就拦下来，别等 API 报一个看不懂的错
        if !submission.images.is_empty() && !self.model.vision {
            self.input.restore(submission);
            self.toast.show(
                ToastKind::Error,
                format!("{} 不看图片，用 /model 换一个支持视觉的模型", self.model.id),
            );
            return;
        }
        let Submission { text, images } = submission;
        // /model、/md：查看或切换模型、显示 markdown 样例。本地命令，不发给模型
        if images.is_empty() {
            let mut words = text.split_whitespace();
            if words.next() == Some("/model") {
                let name = words.next().unwrap_or("");
                self.messages.push(Role::User, text.clone());
                self.switch_model(name);
                return;
            }
            if text.trim() == "/md" {
                self.messages.push(Role::User, text);
                self.messages
                    .push(Role::Assistant, MARKDOWN_DEMO.to_string());
                return;
            }
        }

        // 屏幕上显示的文字：图片用一行说明代替，真正的图存在历史里发给模型
        self.messages.push(Role::User, shown_text(&text, &images));
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(UserContent::Text(text));
        }
        for image in &images {
            content.push(UserContent::Image {
                mime: image.mime.to_string(),
                data: image.data.clone(),
            });
        }
        self.history.push(Message::User(content));
        // 后台任务要拿走自己的一份数据（'static）：历史复制一份，Sender 给它。
        // model 是 &'static，直接带进去就行
        let (events_tx, events) = mpsc::channel();
        let handle =
            self.runtime
                .spawn(agent::run_turn(self.model, self.history.clone(), events_tx));
        self.running = Some(RunningTurn {
            events,
            handle,
            approval: None,
        });
    }

    /// 不带名字：列出所有模型。带名字：换成那个模型，之前的对话接着用
    fn switch_model(&mut self, name: &str) {
        let reply = if name.is_empty() {
            let mut list = String::from("可用的模型（`/model 名字` 切换）：\n");
            for model in llm::MODELS {
                let full = format!("{}/{}", model.provider, model.id);
                let current = if std::ptr::eq(model, self.model) {
                    "（当前）"
                } else {
                    ""
                };
                // 贴图之前得知道哪个模型看图
                let vision = if model.vision { "（能看图）" } else { "" };
                list.push_str(&format!("\n- `{full}`{current}{vision}"));
            }
            list
        } else if let Some(model) = llm::find(name) {
            self.model = model;
            format!("已切换到 `{name}`")
        } else {
            format!("⚠ 没有叫 `{name}` 的模型，输入 /model 查看全部")
        };
        self.messages.push(Role::Assistant, reply);
    }

    /// 看看 agent 有没有新消息。try_recv 不会阻塞：没有就马上返回。
    /// 显示交给 TurnView，这里只管把回复和工具结果存进历史。收到了东西返回 true
    fn receive_events(&mut self) -> bool {
        let Some(running) = &mut self.running else {
            return false;
        };
        let mut received = false;
        let mut done = false;
        let full_access = self.permission == PermissionMode::FullAccess;
        while let Ok(event) = running.events.try_recv() {
            received = true;
            let messages = &mut self.messages;
            match event {
                AgentEvent::RequestStart => self.turn.request_start(),
                AgentEvent::Stream(event) => self.turn.stream(messages, event),
                AgentEvent::Reply(reply) => {
                    self.turn.reply(messages, &reply);
                    // 历史里存完整的回复（包括思考），下次请求要原样传回去
                    self.history.push(Message::Assistant(reply));
                }
                // full access：不弹面板，直接替用户说“允许”
                AgentEvent::Approve { call, reply } if full_access => {
                    self.turn.answered(messages, &call.id, true);
                    let _ = reply.send(true);
                }
                AgentEvent::Approve { call, reply } => {
                    self.turn.ask_approval(messages, &call);
                    running.approval = Some(Approval {
                        prompt: ApprovalPrompt::new(&call),
                        call_id: call.id,
                        reply,
                    });
                }
                AgentEvent::ToolResult(result) => {
                    self.turn.tool_result(messages, &result);
                    self.history.push(Message::ToolResult(result));
                }
                AgentEvent::Error(e) => self.turn.error(messages, &e),
                AgentEvent::Done => done = true,
            }
        }
        if done {
            self.turn.done();
            self.running = None;
        }
        received
    }

    /// agent 在等用户确认
    fn is_asking(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.approval.is_some())
    }

    fn approval_mut(&mut self) -> Option<&mut Approval> {
        self.running.as_mut()?.approval.as_mut()
    }

    /// 切换权限模式。切到 full access 时如果正好在问，就当用户点了允许
    fn set_permission(&mut self, mode: PermissionMode) {
        self.permission = mode;
        let message = match mode {
            PermissionMode::AlwaysAsk => "always ask：改文件、跑命令前会先问你",
            PermissionMode::FullAccess => "full access：改文件、跑命令都不再问",
        };
        self.toast.show(ToastKind::Success, message);
        if mode == PermissionMode::FullAccess && self.is_asking() {
            self.answer(Choice::Allow);
        }
    }

    /// 用户做出了选择：告诉 agent，面板收起来
    fn answer(&mut self, choice: Choice) {
        if choice == Choice::AllowAll {
            // 切到 full access 时，set_permission 会顺手把正在问的这个答成“允许”
            self.set_permission(PermissionMode::FullAccess);
            return;
        }
        let allowed = choice.allowed();
        if let Some(running) = &mut self.running
            && let Some(approval) = running.approval.take()
        {
            self.turn
                .answered(&mut self.messages, &approval.call_id, allowed);
            // agent 已经不在了（比如出错结束）的话发送会失败，忽略
            let _ = approval.reply.send(allowed);
        }
    }

    /// 取消正在跑的回合
    fn cancel(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        // abort 让后台任务在下一个 await 的地方停下。它手里的东西都会被 drop：
        // 正在读的网络回复、正在跑的 bash 进程（kill_on_drop）
        running.handle.abort();
        for call_id in self.turn.cancel(&mut self.messages) {
            self.history.push(Message::ToolResult(ToolResult {
                call_id,
                content: "用户取消了".to_string(),
                is_error: true,
            }));
        }
    }

    // &mut self：消息区画的时候要修正自己的滚动位置
    fn render(&mut self, frame: &mut Frame) {
        // 底部是输入框，或者在等确认时换成确认面板。高度随内容变化，但至少给消息区留 3 行
        let screen = frame.area();
        let max_height = screen.height.saturating_sub(3);
        let bottom_height = match self.running.as_ref().and_then(|r| r.approval.as_ref()) {
            Some(approval) => approval.prompt.height().min(max_height),
            None => self.input.height(screen.width, max_height),
        };
        let [messages_area, bottom_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(bottom_height)])
                .areas(screen);

        frame.render_widget(&mut self.messages, messages_area);
        // 确认面板出现时权限标签不在屏幕上，顺手清掉它的区域，免得看不见的标签还能悬停和点击
        if self.is_asking() {
            self.permission_badge.hide();
        }
        if let Some(approval) = self.approval_mut() {
            // 确认时不显示光标：这时打字不会进输入框
            frame.render_widget(&mut approval.prompt, bottom_area);
        } else {
            frame.render_widget(&mut self.input, bottom_area);
            // 权限模式写在输入框下边框上，靠右，左右各让出 2 格不压住圆角
            let border = Rect::new(
                bottom_area.x + 2,
                bottom_area.bottom().saturating_sub(1),
                bottom_area.width.saturating_sub(4),
                1,
            );
            self.permission_badge
                .render(self.permission, border, frame.buffer_mut());
            // 在等回复、在思考：输入框上边框左边显示 thinking 和秒数
            self.drawn_thinking = self.turn.thinking_seconds();
            if let Some(seconds) = self.drawn_thinking {
                let title = Rect::new(
                    bottom_area.x + 2,
                    bottom_area.y,
                    bottom_area.width.saturating_sub(4),
                    1,
                );
                frame.render_widget(thinking_title(seconds), title);
            }
            // 鼠标停在标签上时在输入框上面弹提示（写着快捷键），盖在消息区上面
            self.permission_badge
                .render_tooltip(screen, bottom_area.y, frame.buffer_mut());
            // 真光标只能通过 Frame 设置：输入框算坐标，这里负责放光标
            if let Some(pos) = self.input.cursor_position(bottom_area) {
                frame.set_cursor_position(pos);
            }
        }
        // 通知最后画，盖在所有东西上面
        frame.render_widget(&self.toast, screen);
    }
}

/// 画一帧，前后包上“同步更新”（ESC [ ? 2026 h / l）。
/// 终端收到开始标记后先不刷新屏幕，等结束标记来了再一次性显示整帧。
/// 不包的话，终端可能在半帧的时候就刷新：光标正停在消息区写字的位置，看起来就是光标乱跳、闪。
/// 不支持的终端会忽略这两个序列
fn draw(terminal: &mut DefaultTerminal, render: impl FnOnce(&mut Frame)) -> io::Result<()> {
    execute!(io::stdout(), BeginSynchronizedUpdate)?;
    let result = terminal.draw(render).map(|_| ());
    execute!(io::stdout(), EndSynchronizedUpdate)?;
    result
}

/// markdown 渲染效果的样例，发 /md 就显示这一份
const MARKDOWN_DEMO: &str = include_str!("ui/demo.md");

/// 输入框上方的“✻ thinking 3s · esc 取消”
fn thinking_title(seconds: u64) -> Line<'static> {
    Line::from(vec![
        Span::styled(" ✻ ", Style::new().fg(ACCENT)),
        Span::styled("thinking", Style::new().fg(ACCENT).italic()),
        Span::styled(format!(" {seconds}s · esc 取消 "), Style::new().fg(MUTED)),
    ])
}

/// 用户消息在屏幕上显示的文字：原来的文字后面跟上每张图的说明
fn shown_text(text: &str, images: &[Attachment]) -> String {
    let mut shown = text.to_string();
    for image in images {
        if !shown.is_empty() {
            shown.push(' ');
        }
        shown.push_str(&image.label());
    }
    shown
}
