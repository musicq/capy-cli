//! Mouse pointer shape. Asks the terminal to switch the pointer with the OSC 22 escape sequence.
//! Only kitty, Ghostty and a few others support it; terminals like Zed ignore the sequence without printing garbage

use std::io::{self, Write};

use super::screen::Out;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Pointer {
    /// Unspecified, leave it to the terminal (sends an empty OSC 22)
    #[default]
    Reset,
    /// Text I-beam
    Text,
    /// Normal arrow
    Arrow,
    /// Up-down double arrow: can be dragged up and down to resize
    ResizeVertical,
    /// Hand: can be clicked
    Hand,
}

impl Pointer {
    /// OSC 22 uses CSS cursor names
    fn css_name(self) -> &'static str {
        match self {
            Pointer::Reset => "",
            Pointer::Text => "text",
            Pointer::Arrow => "default",
            Pointer::ResizeVertical => "ns-resize",
            Pointer::Hand => "pointer",
        }
    }

    /// Switch the pointer
    pub fn apply(self) -> io::Result<()> {
        let mut out = Out::default();
        self.write(&mut out)?;
        out.flush()
    }

    /// Write the escape sequence that switches it: ESC ] 22 ; name ESC \
    pub fn write(self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b]22;{}\x1b\\", self.css_name())
    }
}
