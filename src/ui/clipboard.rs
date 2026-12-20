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

    /// 剪贴板里的图片，原始像素是 RGBA。剪贴板里没有图（是文字或者空的）会返回 Err
    pub fn image(&mut self) -> Result<arboard::ImageData<'static>, arboard::Error> {
        self.native()?.get_image()
    }

    /// 剪贴板里的文字。没有文字（比如是图片）返回 None
    pub fn text(&mut self) -> Option<String> {
        self.native().ok()?.get_text().ok()
    }

    fn copy_native(&mut self, text: &str) -> Result<(), arboard::Error> {
        self.native()?.set_text(text)
    }

    fn native(&mut self) -> Result<&mut arboard::Clipboard, arboard::Error> {
        if self.native.is_none() {
            self.native = Some(arboard::Clipboard::new()?);
        }
        Ok(self.native.as_mut().expect("上面刚创建过"))
    }
}

/// OSC 52 格式：ESC ] 52 ; c ; <base64 编码的文字> BEL。c 表示系统剪贴板
fn copy_osc52(text: &str) -> io::Result<()> {
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    out.flush()
}
