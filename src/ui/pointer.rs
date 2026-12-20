//! 鼠标指针形状。用 OSC 22 转义序列请求终端切换指针。
//! 只有 kitty、Ghostty 等终端支持；Zed 等不支持的终端会直接忽略这段序列，不会出乱码

use std::io::{self, Write};

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Pointer {
    /// 不指定，交给终端自己决定（发一个空的 OSC 22）
    #[default]
    Reset,
    /// 文本 I 形
    Text,
    /// 普通箭头
    Arrow,
    /// 上下双向箭头，表示可以上下拖动调整大小
    ResizeVertical,
    /// 手形，表示可以点
    Hand,
}

impl Pointer {
    /// OSC 22 用的是 CSS cursor 的名字
    fn css_name(self) -> &'static str {
        match self {
            Pointer::Reset => "",
            Pointer::Text => "text",
            Pointer::Arrow => "default",
            Pointer::ResizeVertical => "ns-resize",
            Pointer::Hand => "pointer",
        }
    }

    /// 把切换指针的转义序列写到终端：ESC ] 22 ; 名字 ESC \
    pub fn apply(self) -> io::Result<()> {
        let mut out = io::stdout();
        write!(out, "\x1b]22;{}\x1b\\", self.css_name())?;
        out.flush()
    }
}
