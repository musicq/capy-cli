//! Put text on the system clipboard.
//!
//! First try the system clipboard directly (arboard: NSPasteboard on macOS); when running locally that's the most reliable and works in any terminal.
//! When that isn't possible (e.g. running on a remote machine over SSH, with no GUI there) fall back to OSC 52:
//! write an escape sequence and let the terminal put it on your local clipboard for us. Ghostty, kitty and others support it;
//! terminals that don't simply ignore it

use std::io::{self, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::screen::Out;

#[derive(Default)]
pub struct Clipboard {
    /// Created on the first copy and kept afterwards: on Linux the clipboard content belongs to the program that created it,
    /// so if we dropped it right away, the copied content would go with it
    native: Option<arboard::Clipboard>,
}

impl Clipboard {
    pub fn copy(&mut self, text: &str) -> io::Result<()> {
        if self.copy_native(text).is_ok() {
            return Ok(());
        }
        copy_osc52(text)
    }

    /// The image on the clipboard, raw RGBA pixels. Returns Err when there's no image (text or empty)
    pub fn image(&mut self) -> Result<arboard::ImageData<'static>, arboard::Error> {
        self.native()?.get_image()
    }

    /// The text on the clipboard. None when there's no text (e.g. an image)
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
        Ok(self.native.as_mut().expect("just created above"))
    }
}

/// OSC 52 format: ESC ] 52 ; c ; <base64-encoded text> BEL. c means the system clipboard
fn copy_osc52(text: &str) -> io::Result<()> {
    let mut out = Out::default();
    write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    out.flush()
}
