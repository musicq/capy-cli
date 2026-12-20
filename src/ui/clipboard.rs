//! 把文字放进系统剪贴板。
//!
//! 优先直接调系统剪贴板（arboard：macOS 上是 NSPasteboard），本机运行时最可靠，不挑终端。
//! 调不了的时候（比如通过 SSH 在远程机器上跑，远程没有图形界面）退回 OSC 52：
//! 往终端写一段转义序列，让终端替我们写进你本机的剪贴板。Ghostty、kitty 等支持；
//! 不支持的终端会直接忽略

use std::io::{self, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

#[derive(Default)]
pub struct Clipboard {
    /// 第一次复制时才创建，之后一直留着：Linux 上剪贴板内容归创建它的程序所有，
    /// 用完马上丢掉的话，复制的内容也跟着没了
    native: Option<arboard::Clipboard>,
}

impl Clipboard {
    pub fn copy(&mut self, text: &str) -> io::Result<()> {
        if self.copy_native(text).is_ok() {
            return Ok(());
        }
        copy_osc52(text)
    }

    fn copy_native(&mut self, text: &str) -> Result<(), arboard::Error> {
        let clipboard = match &mut self.native {
            Some(clipboard) => clipboard,
            None => self.native.insert(arboard::Clipboard::new()?),
        };
        clipboard.set_text(text)
    }
}

/// OSC 52 格式：ESC ] 52 ; c ; <base64 编码的文字> BEL。c 表示系统剪贴板
fn copy_osc52(text: &str) -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    out.flush()
}
