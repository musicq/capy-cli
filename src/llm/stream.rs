//! 适配器的输出：一串事件。

use anyhow::anyhow;
use tokio::sync::mpsc;

use super::types::AssistantMessage;

/// 适配器发出来的事件。增量事件只是给界面实时显示用的，
/// 最后一定有一个 Done，里面是拼好的完整回复，agent 把它存进历史，不用自己拼增量
#[derive(Debug)]
pub enum StreamEvent {
    /// 一小段新的文字
    TextDelta(String),
    /// 一小段新的思考内容。界面现在只用它知道“在思考”，不显示内容；
    /// 内容留着：适配器的测试靠它检查解析对不对，以后想显示也不用改适配器。
    /// 用 allow 不用 expect：测试里读了它，测试编译时这个警告本来就不会出现
    ThinkingDelta(#[allow(dead_code, reason = "界面暂时不显示思考内容")] String),
    /// 开始写一个工具调用了（参数还在路上，写文件时参数可能很长）
    ToolCallStart { name: String },
    /// 最后一个事件，带着拼好的完整回复
    Done(AssistantMessage),
}

type Item = anyhow::Result<StreamEvent>;

/// 包一层 tokio mpsc 的接收端。适配器在后台任务里往 EventSender 发事件，
/// 上层从这里一个个取。以后想换成 futures::Stream，只改这个文件
pub struct EventStream {
    rx: mpsc::Receiver<Item>,
}

/// 发送端，适配器用
pub struct EventSender {
    tx: mpsc::Sender<Item>,
}

impl EventStream {
    /// 建一对发送端和 EventStream
    pub fn channel() -> (EventSender, EventStream) {
        let (tx, rx) = mpsc::channel(64);
        (EventSender { tx }, EventStream { rx })
    }

    /// 下一个事件。None 表示后台任务已经结束、发送端都没了
    pub async fn next(&mut self) -> Option<Item> {
        self.rx.recv().await
    }
}

impl EventSender {
    /// 发一个事件。上层已经不要了（EventStream 被 drop，比如用户取消了）就返回错误，
    /// 适配器看到错误就停下，不用再读网络了
    pub async fn send(&self, event: StreamEvent) -> anyhow::Result<()> {
        self.tx
            .send(Ok(event))
            .await
            .map_err(|_| anyhow!("没人接收了"))
    }

    /// 报告出错。上层不在了就算了
    pub async fn error(&self, error: anyhow::Error) {
        let _ = self.tx.send(Err(error)).await;
    }
}
