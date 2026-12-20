//! 适配器的输出：一串事件。

use anyhow::bail;
use tokio::sync::mpsc;

use super::types::AssistantMessage;

/// 适配器发出来的事件。第 3 步做流式时再加 TextDelta、ThinkingDelta 这些增量事件
#[derive(Debug)]
pub enum StreamEvent {
    /// 最后一个事件，带着拼好的完整回复
    Done(AssistantMessage),
}

type Item = anyhow::Result<StreamEvent>;

/// 包一层 tokio mpsc 的接收端。适配器在后台任务里往 Sender 发事件，
/// 上层从这里一个个取。以后想换成 futures::Stream，只改这个文件
pub struct EventStream {
    rx: mpsc::Receiver<Item>,
}

impl EventStream {
    /// 给适配器用：建一对发送端和 EventStream
    pub fn channel() -> (mpsc::Sender<Item>, EventStream) {
        let (tx, rx) = mpsc::channel(64);
        (tx, EventStream { rx })
    }

    /// 下一个事件。None 表示后台任务已经结束、发送端都没了
    pub async fn next(&mut self) -> Option<Item> {
        self.rx.recv().await
    }

    /// 不关心过程，只要最后的完整回复。
    ///
    /// 现在只有 Done 一种事件，循环第一次就会 return，clippy 会说“这个循环不会真的循环”。
    /// 用 expect 而不是 allow：第 3 步加了增量事件、循环真的会转起来以后，
    /// 编译器会反过来提醒我们把这行删掉
    #[expect(clippy::never_loop, reason = "第 3 步加增量事件后才会真的循环")]
    pub async fn finish(mut self) -> anyhow::Result<AssistantMessage> {
        while let Some(event) = self.next().await {
            match event? {
                StreamEvent::Done(message) => return Ok(message),
            }
        }
        bail!("回复还没完成，连接就断了")
    }
}
