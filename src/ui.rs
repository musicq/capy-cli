mod clipboard;
mod input;
mod messages;
mod pointer;
mod theme;
mod toast;

use std::io;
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

use clipboard::Clipboard;
use input::InputBox;
use messages::{MessageList, MouseResult, Role};
use pointer::Pointer;
use toast::{Toast, ToastKind};

/// ui 模块对外只暴露这一个函数
pub fn run() -> io::Result<()> {
    let mut app = App::default();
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

#[derive(Default)]
struct App {
    messages: MessageList,
    input: InputBox,
    /// 当前请求终端显示的鼠标指针，只在变化时才重新发送
    pointer: Pointer,
    clipboard: Clipboard,
    /// 右上角弹出的通知（“已复制”）
    toast: Toast,
    exit: bool,
}

impl App {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.exit {
            // 拖选到边上时的自动滚动是按时间走的：每一轮先看看到点没有。
            // 放在这里而不是只在“等事件超时”时做，是因为鼠标一直在动的话事件不断，永远等不到超时
            self.messages.on_tick();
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
        // 两个里面取更早的那个；Option 的 min 会把 None 当成最小，所以要分开处理
        match (self.toast.next_frame(), self.messages.next_tick()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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

    /// 发送一条用户消息。现在用 echo 假装回复，以后换成真正调用 agent
    fn send(&mut self, text: String) {
        let reply = mock_reply(&text);
        // text 的所有权移进消息列表，之后这里就不能再用 text 了，所以先算好 reply
        self.messages.push(Role::User, text);
        self.messages.push(Role::Assistant, reply);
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

/// markdown 渲染效果的样例，发 /md 就回这一份
const MARKDOWN_DEMO: &str = include_str!("ui/demo.md");

/// 假回复：/md 回 markdown 样例，其他原样 echo 回去（助手消息按 markdown 渲染，
/// 所以直接粘贴一段 markdown 发送，也能看到渲染效果）
fn mock_reply(text: &str) -> String {
    match text.trim() {
        "/md" => MARKDOWN_DEMO.to_string(),
        _ => format!("echo: {text}"),
    }
}
