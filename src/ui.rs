mod input;

use std::io;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::{DefaultTerminal, Frame};

use input::InputBox;

/// ui 模块对外只暴露这一个函数
pub fn run() -> io::Result<()> {
    let mut app = App::default();
    ratatui::run(|terminal| app.run(terminal))
}

#[derive(Default)]
struct App {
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
                    // 其他按键都交给输入框自己处理
                    _ => self.input.handle_key(key),
                }
            }
        }
        Ok(())
    }

    fn render(&mut self, frame: &mut Frame) {
        // 上面占满剩余空间，底部固定 5 行（上下边框 + 3 行文字）
        let [_, input_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(5)]).areas(frame.area());

        // &mut：输入框画的时候要修正自己的滚动位置
        frame.render_widget(&mut self.input, input_area);
    }
}
