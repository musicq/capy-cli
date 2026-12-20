//! agent 循环：一个用户回合 = 可能好几次模型请求。
//!
//! 用户发一句话 → 请求模型 → 模型说要调用工具 → 执行工具，把结果加进历史 → 再请求模型 → ……
//! 直到模型不再调用工具，这一回合才结束。这就是 coding agent 和聊天机器人的本质区别。
//!
//! agent 跑在 tokio 后台任务里，只认识 llm 的统一类型，不知道背后是哪家模型；
//! 也不认识 UI 的组件，只通过 channel 把发生的事（AgentEvent）告诉界面

use std::sync::mpsc::Sender;

use anyhow::{anyhow, bail};
use tokio::sync::oneshot;

use crate::llm::{
    self, AssistantMessage, Context, Message, Model, StopReason, StreamEvent, ToolCall, ToolResult,
};
use crate::tools;

/// agent 告诉界面的事
pub enum AgentEvent {
    /// 开始一次模型请求（界面可以显示“思考中…”）
    RequestStart,
    /// 模型回复的增量：一段文字、一段思考、开始写某个工具调用。只是给界面实时显示用的
    Stream(StreamEvent),
    /// 模型回复了一条消息。界面要把它存进自己的历史，下一回合要用
    Reply(AssistantMessage),
    /// 要执行一个会改文件或跑命令的工具，请用户确认。
    /// 界面通过 reply 回答：true 允许，false 拒绝。oneshot 是只能发一次的 channel，正好用来问一个问题
    Approve {
        call: ToolCall,
        reply: oneshot::Sender<bool>,
    },
    /// 一个工具执行完了。同样要存进历史
    ToolResult(ToolResult),
    /// 出错了，这一回合提前结束
    Error(String),
    /// 这一回合结束了
    Done,
}

/// 跑一个回合。history 里最后一条是用户刚发的消息
pub async fn run_turn(model: &'static Model, history: Vec<Message>, events: Sender<AgentEvent>) {
    if let Err(e) = turn(model, history, &events).await {
        // {:#} 会把 anyhow 错误的整条原因链打印出来
        let _ = events.send(AgentEvent::Error(format!("{e:#}")));
    }
    let _ = events.send(AgentEvent::Done);
}

async fn turn(
    model: &'static Model,
    history: Vec<Message>,
    events: &Sender<AgentEvent>,
) -> anyhow::Result<()> {
    let provider = llm::provider_for(&model.api);
    let mut ctx = Context {
        system: system_prompt(),
        messages: history,
        tools: tools::specs(),
    };

    loop {
        emit(events, AgentEvent::RequestStart)?;
        // 一边收一边把增量转给界面，收到 Done 就是完整的回复
        let mut stream = provider.stream(model, &ctx);
        let reply = loop {
            match stream.next().await {
                Some(Ok(StreamEvent::Done(reply))) => break reply,
                Some(Ok(event)) => emit(events, AgentEvent::Stream(event))?,
                Some(Err(e)) => return Err(e),
                None => bail!("回复还没完成，连接就断了"),
            }
        };
        ctx.messages.push(Message::Assistant(reply.clone()));
        emit(events, AgentEvent::Reply(reply.clone()))?;

        let calls: Vec<_> = reply.tool_calls().cloned().collect();
        if calls.is_empty() {
            return Ok(());
        }
        // 输出被截断时，最后一个工具调用的参数可能只写了一半；被拒绝时回复本身就不该继续。
        // 这两种都不执行，这一回合到此为止。每个工具调用都必须有结果（不然下次请求 API 会报错），
        // 所以给每个调用一个说明
        if matches!(reply.stop, StopReason::MaxTokens | StopReason::Refusal) {
            for call in &calls {
                let result = ToolResult {
                    call_id: call.id.clone(),
                    content: "没有执行：回复被截断或被拒绝，工具调用可能不完整".to_string(),
                    is_error: true,
                };
                emit(events, AgentEvent::ToolResult(result))?;
            }
            return Ok(());
        }

        // 一个一个执行，结果都加进历史，然后带着结果再请求一次
        for (i, call) in calls.iter().enumerate() {
            if tools::needs_approval(&call.name) && !ask(events, call).await? {
                // 用户拒绝了：这个和后面的都不执行，结束这一回合，等用户说接下来怎么办。
                // 每个工具调用都必须有结果，不然下次请求 API 会报错，所以没执行的也要给一个
                for (j, skipped) in calls[i..].iter().enumerate() {
                    let content = if j == 0 {
                        "用户拒绝了这个操作"
                    } else {
                        "没有执行：用户拒绝了前面的操作"
                    };
                    let result = ToolResult {
                        call_id: skipped.id.clone(),
                        content: content.to_string(),
                        is_error: true,
                    };
                    emit(events, AgentEvent::ToolResult(result))?;
                }
                return Ok(());
            }
            let result = tools::run(call).await;
            ctx.messages.push(Message::ToolResult(result.clone()));
            emit(events, AgentEvent::ToolResult(result))?;
        }
    }
}

/// 问用户要不要执行这个工具调用。界面没回答就关了，当作拒绝
async fn ask(events: &Sender<AgentEvent>, call: &ToolCall) -> anyhow::Result<bool> {
    let (reply, answer) = oneshot::channel();
    emit(
        events,
        AgentEvent::Approve {
            call: call.clone(),
            reply,
        },
    )?;
    Ok(answer.await.unwrap_or(false))
}

/// 发给界面。界面已经关了的话就别再干了
fn emit(events: &Sender<AgentEvent>, event: AgentEvent) -> anyhow::Result<()> {
    events.send(event).map_err(|_| anyhow!("界面已经关闭"))
}

fn system_prompt() -> String {
    let cwd = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    format!(
        "You are wren, a coding agent running in the user's terminal.\n\
         Working directory: {cwd}\n\
         Use the tools to look at the actual files instead of guessing. \
         Read a file before editing it, and prefer edit_file for changes to existing files. \
         Relative paths are relative to the working directory. \
         Keep answers concise, and reply in the same language as the user."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::UserContent;

    /// 真的去调 DeepSeek：要联网、要 DEEPSEEK_API_KEY，还花钱，所以平时不跑。
    /// 手动跑：cargo test live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_tool_loop() {
        let model = llm::find(llm::DEFAULT_MODEL).unwrap();
        let question = "Read Cargo.toml and tell me the package name. Answer with just the name.";
        let history = vec![Message::User(vec![UserContent::Text(question.to_string())])];
        let (tx, rx) = std::sync::mpsc::channel();
        run_turn(model, history, tx).await;

        let mut used_tool = false;
        let mut answer = String::new();
        for event in rx.try_iter() {
            match event {
                AgentEvent::RequestStart => println!("→ 请求模型"),
                AgentEvent::Stream(_) => {}
                AgentEvent::Reply(reply) => {
                    for call in reply.tool_calls() {
                        println!("  调用 {}", tools::describe(call));
                    }
                    answer = reply.text();
                }
                AgentEvent::ToolResult(result) => {
                    used_tool = true;
                    println!(
                        "  结果 {} 字节, is_error={}",
                        result.content.len(),
                        result.is_error
                    );
                }
                AgentEvent::Approve { .. } => panic!("这个问题不应该需要确认"),
                AgentEvent::Error(e) => panic!("出错：{e}"),
                AgentEvent::Done => println!("✓ 回合结束"),
            }
        }
        println!("回答：{answer}");
        assert!(used_tool, "模型应该先读文件");
        assert!(answer.contains("wren"));
    }
}
