mod llm;
mod ui;

use std::io;

fn main() -> io::Result<()> {
    ui::run()
}
