mod agent;
mod attachment;
mod llm;
mod prompt;
mod tools;
mod ui;

use std::io;

fn main() -> io::Result<()> {
    ui::run()
}
