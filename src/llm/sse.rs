//! SSE（Server-Sent Events）逐行解析，两个适配器共用。
//!
//! 流式回复的格式是一行一行的文字：
//!
//! ```text
//! data: {"choices": [...]}      ← 一个事件的数据
//!                               ← 空行 = 这个事件结束
//! : keep-alive                  ← 冒号开头是注释，忽略
//! event: message_stop           ← 事件名（Anthropic 用，数据里也有，我们不看）
//! ```
//!
//! 网络是一块块收字节的，一块可能只有半行，也可能把一个汉字从中间切开，
//! 所以先攒字节，凑够一整行再按 UTF-8 解码

/// 喂字节进去，吐出完整事件的 data
#[derive(Default)]
pub struct SseParser {
    /// 还没凑成一整行的字节
    buf: Vec<u8>,
    /// 当前事件已经收到的 data（一个事件可以有多行 data，用 \n 连起来）
    data: String,
    /// 当前事件有没有 data 行
    has_data: bool,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            // drain 把这一行（连同 \n）从 buf 里拿出来
            let raw: Vec<u8> = self.buf.drain(..=end).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\n', '\r']);

            if line.is_empty() {
                // 空行：一个事件结束
                if self.has_data {
                    events.push(std::mem::take(&mut self.data));
                    self.has_data = false;
                }
            } else if let Some(value) = line.strip_prefix("data:") {
                if self.has_data {
                    self.data.push('\n');
                }
                // 冒号后面的一个空格不算内容
                self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
                self.has_data = true;
            }
            // 其他行（注释、event:、id:）不需要
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_events_across_chunks() {
        let mut parser = SseParser::default();
        let text = "data: 你好\r\n\r\n: ping\n\nevent: x\ndata: a\ndata: b\n\n";
        let mut events = Vec::new();
        // 一个字节一个字节地喂：汉字会被切开
        for byte in text.as_bytes() {
            events.extend(parser.push(&[*byte]));
        }
        assert_eq!(events, ["你好", "a\nb"]);
    }
}
