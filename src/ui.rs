mod input;
mod messages;

use std::io;

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::supports_keyboard_enhancement;
use ratatui::layout::{Constraint, Layout};
use ratatui::{DefaultTerminal, Frame};

use input::InputBox;
use messages::{MessageList, Role};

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
        let result = app.run(terminal);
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
    exit: bool,
}

impl App {
    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.exit {
            terminal.draw(|frame| self.render(frame))?;

            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::Esc => self.exit = true,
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
        }
        Ok(())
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
        // 输入框高度随内容变化：文字 3 到 6 行，再加上下边框
        let input_height = self.input.height(frame.area().width);
        let [messages_area, input_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(input_height)])
                .areas(frame.area());

        frame.render_widget(&mut self.messages, messages_area);
        frame.render_widget(&self.input, input_area);
        // 真光标只能通过 Frame 设置：输入框算坐标，这里负责放光标
        if let Some(pos) = self.input.cursor_position(input_area) {
            frame.set_cursor_position(pos);
        }
    }
}

/// 假回复：原样 echo 回去
fn mock_reply(text: &str) -> String {
    format!("echo: {text}")
}
