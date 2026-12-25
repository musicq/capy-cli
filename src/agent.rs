//! The agent loop: one user turn = possibly several model requests.
//!
//! The user says something -> request the model -> the model asks to call tools -> run them, add the results to the history -> request the model again -> ...
//! The turn only ends when the model stops calling tools. That's the essential difference between a coding agent and a chatbot.
//!
//! The agent runs in a tokio background task and only knows llm's unified types, not which vendor is behind them;
//! it doesn't know who shows the conversation either, and only tells the session (session.rs) what happens
//! (AgentEvent) through a channel

use std::sync::Arc;

use anyhow::{anyhow, bail};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::compact::{self, NoSummary, Plan};
use crate::llm::{
    self, AssistantMessage, Context, Message, Model, Provider, Refusal, RetryInfo, StopReason,
    StreamEvent, ToolCall, ToolResult, Tries, Until,
};
use crate::sandbox::Opening;
use crate::tools::{self, AccessRequest, Host, Kit};

/// Where the agent's events go: the session folds them into the history and tells its clients.
/// Unbounded, so the agent never waits for anyone
pub type Events = UnboundedSender<AgentEvent>;

/// The error of a turn whose reply ended in the middle for lack of room
pub const CUT_OFF_FULL: &str = "the reply was cut off: the context window is full";

/// What the agent tells the session
pub enum AgentEvent {
    /// Before every model request: the session answers with the conversation to send, with what the user said since the
    /// last one. The session has the only copy: it has folded in everything the agent sent before this
    Step(oneshot::Sender<Next>),
    /// The summary that [`Next::Compact`] asked for, or why there is none. Another `Step` follows
    Compacted(Result<String, String>),
    /// A model request starts (the UI can show "thinking")
    RequestStart,
    /// A delta of the model's reply: some text, some thinking, a tool call starting. Only for live display in the UI
    Stream(StreamEvent),
    /// The provider doesn't take the thinking of earlier replies any more: leave it out from here on. The same request
    /// follows once more, after another `Step`
    ForgetThinking,
    /// The provider refused the request because the conversation doesn't fit. Another `Step` follows
    TooLong,
    /// The model replied with a message. Goes into the history
    Reply(AssistantMessage),
    /// About to run a call that is hard to undo (tools::risk); ask the user to approve. reason says why it asks.
    /// The UI answers through reply: true allows, false denies. oneshot is a channel that sends exactly once, just right for asking one question
    Approve {
        call: ToolCall,
        reason: &'static str,
        /// What is open to the command if the user agrees, besides what is open anyway
        opens: Vec<Opening>,
        reply: oneshot::Sender<bool>,
    },
    /// A call needs something that the sandbox closes. The session asks the user to open it, and does so. The answer is
    /// for the model: what is open now, or that it isn't
    Access {
        call: ToolCall,
        request: AccessRequest,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Start a sub-agent. The session does it, so that nothing starts for a turn that is over. The answer is the
    /// call's result
    StartAgent {
        call: ToolCall,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// The request failed before anything came back. After this wait it is sent once more, following another `Step` if it
    /// isn't the one for a summary
    Retry(RetryInfo),
    /// Something of the summary arrived. Of other replies `Stream` says it
    Answered,
    /// This call runs now: it needs no approval, or has it
    ToolStart(String),
    /// A successful, billable DeepSeek search or fetch, independent of the chat model.
    WebRequest,
    /// A tool finished running. Also goes into the history
    ToolResult(ToolResult),
    /// Something went wrong; the turn ends early
    Error(String),
    /// The same, after the last try of a request that could have worked in a moment
    GaveUp(String),
    /// The turn is over
    Done,
}

/// What the agent does next, as the session decides
pub enum Next {
    /// Send this conversation. `max_tokens`: what is left for the reply, if that is known
    Go {
        messages: Vec<Arc<Message>>,
        max_tokens: Option<u32>,
        /// A sub-agent is at its limit: its calls don't run any more
        closing: bool,
    },
    /// Have it summarized first
    Compact(Box<Plan>),
    /// The turn has nothing more to do
    Stop,
}

/// Run one turn on the conversation the session has
pub async fn run_turn(
    model: &'static Model,
    effort: Option<&'static str>,
    system: String,
    host: Host,
    events: Events,
) {
    let ctx = Context {
        system,
        effort,
        messages: Vec::new(),
        tools: tools::specs(
            llm::REGISTRY.web.is_some(),
            host.kit,
            host.sandbox.has_rules(),
        ),
        max_tokens: None,
        agent: host.agent.clone(),
    };

    if let Err(e) = turn(model, ctx, &host, &events).await {
        // {:#} prints the whole cause chain of an anyhow error
        let text = format!("{e:#}");
        let _ = events.send(match e.is::<llm::GaveUp>() {
            true => AgentEvent::GaveUp(text),
            false => AgentEvent::Error(text),
        });
    }
    let _ = events.send(AgentEvent::Done);
}

async fn turn(
    model: &'static Model,
    mut ctx: Context,
    host: &Host,
    events: &Events,
) -> anyhow::Result<()> {
    let provider = llm::provider_for(&model.api);
    let mut recoveries = 0;
    let mut forgot = false;
    let mut tries = Tries::default();
    loop {
        let Some(step) = next_step(provider, model, &mut ctx, events).await? else {
            return Ok(());
        };
        emit(events, AgentEvent::RequestStart)?;
        let mut begun = false;
        let reply = match request(provider, model, &ctx, events, &mut begun).await {
            Ok(reply) => reply,
            Err(e) if !begun && llm::trouble(&e).is_some() => {
                wait(&mut tries, e, events).await?;
                continue;
            }
            Err(e) => match llm::refusal(&e) {
                // Once: without thinking there is nothing left to refuse
                Some(Refusal::OldThinking) if !forgot => {
                    tracing::warn!("asking again without earlier thinking: {e:#}");
                    forgot = true;
                    emit(events, AgentEvent::ForgetThinking)?;
                    continue;
                }
                // The session has it summarized, or ends the turn
                Some(Refusal::TooLong) => {
                    tracing::warn!("the conversation is too long: {e:#}");
                    emit(events, AgentEvent::TooLong)?;
                    continue;
                }
                _ => return Err(e),
            },
        };
        forgot = false;
        tries = Tries::default();
        if !handle_reply(reply, host, events, &mut recoveries, step.closing).await? {
            return Ok(());
        }
    }
}

/// Wait until a request that failed may be sent again. The error is why it isn't
async fn wait(tries: &mut Tries, error: anyhow::Error, events: &Events) -> anyhow::Result<()> {
    let Some(trouble) = llm::trouble(&error) else {
        return Err(error);
    };
    let retry = tries.next(trouble).inspect_err(|_| {
        tracing::warn!("giving up: {error:#}");
    })?;
    let time = retry.wait();
    let (attempt, of) = (retry.attempt, retry.of);
    tracing::warn!("asking again in {time:?} ({attempt} of {of}): {error:#}");
    let until = Until::after(time);
    emit(events, AgentEvent::Retry(retry))?;
    until.reached().await;
    Ok(())
}

/// What the session said about the next request, besides the conversation
struct Step {
    closing: bool,
}

/// Get the conversation as it is now into `ctx`, after a compaction if one is due. None: the turn is over
async fn next_step(
    provider: &dyn Provider,
    model: &'static Model,
    ctx: &mut Context,
    events: &Events,
) -> anyhow::Result<Option<Step>> {
    loop {
        let (reply, next) = oneshot::channel();
        emit(events, AgentEvent::Step(reply))?;
        match next.await.map_err(|_| anyhow!("the session is closed"))? {
            Next::Go {
                messages,
                max_tokens,
                closing,
            } => {
                ctx.messages = messages;
                ctx.max_tokens = max_tokens;
                return Ok(Some(Step { closing }));
            }
            Next::Compact(plan) => {
                let summary = summarize(provider, model, ctx, &plan, events).await;
                emit(events, AgentEvent::Compacted(summary))?;
            }
            Next::Stop => return Ok(None),
        }
    }
}

/// Have the model write the summary. The error is a reason for the user
async fn summarize(
    provider: &dyn Provider,
    model: &'static Model,
    ctx: &Context,
    plan: &Plan,
    events: &Events,
) -> Result<String, String> {
    let mut plan = plan.clone();
    // The same system prompt, tools and effort as always, so that it comes from the prompt cache
    let mut ctx = Context {
        max_tokens: Some(plan.max_tokens),
        ..ctx.clone()
    };
    let mut asked_again = false;
    // The size that was refused, if one was
    let mut refused = plan.refused;
    while !plan.as_text {
        ctx.messages = compact::request(&plan, asked_again);
        match ask_for_summary(provider, model, &ctx, events).await {
            Ok(summary) => return Ok(summary),
            Err(Failure::SomethingElse) if !asked_again => asked_again = true,
            Err(Failure::SomethingElse) => return Err(NO_SUMMARY.into()),
            Err(Failure::OldThinking) if !plan.without_thinking => {
                llm::forget_thinking(&mut plan.messages);
                plan.without_thinking = true;
            }
            Err(Failure::OldThinking) => plan.as_text = true,
            Err(Failure::NoRoom) => {
                refused = Some(plan.size);
                plan.as_text = true;
            }
            // It had less room than it should have
            Err(Failure::CutOff) if plan.max_tokens < plan.wanted_tokens => plan.as_text = true,
            Err(Failure::CutOff) => return Err("the summary was cut off".into()),
            Err(Failure::Other(reason)) => return Err(reason),
        }
    }

    ctx.tools = Vec::new();
    for percent in compact::TEXT_PERCENT {
        let most = plan.window.into_iter().chain(refused).min();
        let limit = most.map(|most| most * percent / 100);
        let room = plan
            .window
            .zip(limit)
            .map(|(window, limit)| compact::room(window, limit).try_into().unwrap_or(u32::MAX));
        ctx.max_tokens = Some(plan.wanted_tokens.min(room.unwrap_or(u32::MAX)));
        loop {
            ctx.messages = compact::text_request(&plan, asked_again, limit);
            match ask_for_summary(provider, model, &ctx, events).await {
                Ok(summary) => return Ok(summary),
                Err(Failure::SomethingElse) if !asked_again => asked_again = true,
                Err(Failure::SomethingElse) => return Err(NO_SUMMARY.into()),
                Err(Failure::NoRoom) => {
                    refused.get_or_insert(plan.size);
                    break;
                }
                Err(Failure::CutOff) => return Err("the summary was cut off".into()),
                Err(Failure::OldThinking) => return Err("the request was refused".into()),
                Err(Failure::Other(reason)) => return Err(reason),
            }
        }
    }
    Err("the conversation is too long to summarize".into())
}

const NO_SUMMARY: &str = "the model didn't write a summary";

enum Failure {
    SomethingElse,
    OldThinking,
    NoRoom,
    CutOff,
    Other(String),
}

/// One request for the summary. Clients only hear of its usage, and its tool calls never run
async fn ask_for_summary(
    provider: &dyn Provider,
    model: &'static Model,
    ctx: &Context,
    events: &Events,
) -> Result<String, Failure> {
    let closed = |e: anyhow::Error| Failure::Other(e.to_string());
    let mut tries = Tries::default();
    let mut stream = provider.stream(model, ctx);
    let mut begun = false;
    loop {
        let event = stream.next().await;
        if let Some(Ok(event)) = &event
            && !matches!(event, StreamEvent::Usage(_))
            && !std::mem::replace(&mut begun, true)
        {
            emit(events, AgentEvent::Answered).map_err(closed)?;
        }
        match event {
            Some(Ok(StreamEvent::Done(reply))) => {
                return compact::summary(&reply).map_err(|why| match why {
                    NoSummary::SomethingElse => Failure::SomethingElse,
                    NoSummary::NoRoom => Failure::NoRoom,
                    NoSummary::CutOff => Failure::CutOff,
                    NoSummary::Failed(reason) => Failure::Other(reason.into()),
                });
            }
            Some(Ok(event @ StreamEvent::Usage(_))) => {
                emit(events, AgentEvent::Stream(event)).map_err(closed)?
            }
            Some(Ok(_)) => {}
            Some(Err(e)) if !begun && llm::trouble(&e).is_some() => {
                wait(&mut tries, e, events).await.map_err(closed)?;
                stream = provider.stream(model, ctx);
            }
            Some(Err(e)) => {
                tracing::warn!("the summary request failed: {e:#}");
                return Err(match llm::refusal(&e) {
                    Some(Refusal::OldThinking) => Failure::OldThinking,
                    Some(Refusal::TooLong) => Failure::NoRoom,
                    None => Failure::Other(llm::short_reason(&e)),
                });
            }
            None => {
                let reason = "the connection closed before the summary was complete";
                return Err(Failure::Other(reason.into()));
            }
        }
    }
}

/// One model request. Its deltas go to the UI as they arrive; what it returns is the complete reply. `begun`: some of
/// the reply arrived
async fn request(
    provider: &dyn Provider,
    model: &'static Model,
    ctx: &Context,
    events: &Events,
    begun: &mut bool,
) -> anyhow::Result<AssistantMessage> {
    let mut stream = provider.stream(model, ctx);
    loop {
        match stream.next().await {
            Some(Ok(StreamEvent::Done(reply))) => return Ok(reply),
            Some(Ok(event)) => {
                *begun |= !matches!(event, StreamEvent::Usage(_));
                emit(events, AgentEvent::Stream(event))?
            }
            Some(Err(e)) => return Err(e),
            None => bail!("the connection closed before the reply was complete"),
        }
    }
}

/// Report the reply and its results. Return true when the model should get another request.
async fn handle_reply(
    reply: AssistantMessage,
    host: &Host,
    events: &Events,
    recoveries: &mut u8,
    closing: bool,
) -> anyhow::Result<bool> {
    let calls: Vec<_> = reply.tool_calls().cloned().collect();
    let stop = reply.stop.clone();
    // The UI uses the stop reason in Reply to show a cutoff notice even for text alone.
    emit(events, AgentEvent::Reply(reply))?;
    if calls.is_empty() {
        if stop == StopReason::ContextFull {
            bail!(CUT_OFF_FULL);
        }
        return Ok(false);
    }

    // A cutoff can leave the last call half-written. Skip the whole batch so the model
    // can safely retry it in smaller steps without repeating any side effects.
    let explanation = match stop {
        StopReason::MaxTokens => {
            "Not run: the reply hit the output limit, so none of its tool calls ran.\n\
             Retry with fewer calls per reply. For a large file, use write_file for the first part \
             and edit_file to append the rest in smaller steps."
        }
        StopReason::ContextFull => {
            "Not run: the context window was full and the reply was cut off, so none of its tool calls ran"
        }
        StopReason::Refusal => {
            "Not run: the reply was cut off or refused, so the tool call may be incomplete"
        }
        _ if closing => {
            "Not run: you have reached your limit. Write your report now, without calling tools"
        }
        _ => {
            *recoveries = 0;
            return run_calls(&calls, host, events).await;
        }
    };
    // Even on the last attempt, every call needs a result for the next user turn.
    for call in calls {
        let result = ToolResult {
            call_id: call.id,
            content: explanation.to_string(),
            is_error: true,
            images: Vec::new(),
        };
        emit(events, AgentEvent::ToolResult(result))?;
    }
    match stop {
        StopReason::Refusal => return Ok(false),
        // The session makes room before the next request, or ends the turn
        StopReason::ContextFull => return Ok(true),
        // The session decides how often it may still try
        _ if closing => return Ok(true),
        _ => {}
    }
    if *recoveries >= 2 {
        bail!("the model kept hitting the output limit after two retries");
    }
    *recoveries += 1;
    Ok(true)
}

/// Execute one reply's tool calls in order. Most run straight away; only the risky ones (tools::risk) wait for
/// the user. Returns `Ok(false)` when the user denies an action and the turn should stop early.
async fn run_calls(calls: &[ToolCall], host: &Host, events: &Events) -> anyhow::Result<bool> {
    for (i, call) in calls.iter().enumerate() {
        // Before anything else looks at the call: what isn't offered doesn't exist, whatever the model writes
        if !host.kit.has(&call.name) {
            emit(events, AgentEvent::ToolResult(tools::unknown(call)))?;
            continue;
        }
        if call.name == tools::AGENT {
            let result = start_agent(call, events).await?;
            emit(events, AgentEvent::ToolResult(result))?;
            continue;
        }
        if call.name == tools::ACCESS {
            let result = match tools::parse_access(&call.arguments) {
                Ok(request) => access(call, request, events).await?,
                Err(e) => answered(call, Err(format!("{e:#}"))),
            };
            emit(events, AgentEvent::ToolResult(result))?;
            continue;
        }
        // A file outside the project. `capy -p` has nobody to ask: the call says that it is closed
        if matches!(host.kit, Kit::Full(..))
            && let Some(request) = tools::for_file(call, &host.sandbox.plan())
        {
            let result = access(call, request, events).await?;
            if result.is_error {
                emit(events, AgentEvent::ToolResult(result))?;
                continue;
            }
        }
        let plan = host.sandbox.plan();
        // Dry-run before approval so the user isn't prompted for an edit that is doomed to fail.
        if let Some(result) = tools::check(call, &plan).await {
            emit(events, AgentEvent::ToolResult(result))?;
            continue;
        }
        let blocked = tools::by_sandbox(call, &plan).is_some();
        let risk = tools::risk_in_sandbox(call, &host.root, &plan).filter(|_| !blocked);
        let opens = risk
            .map(|risk| host.sandbox.for_approval(risk.reason))
            .unwrap_or_default();
        if let Some(risk) = risk
            && !ask(events, call, risk.reason, opens.clone()).await?
        {
            // The user denied: don't run this one or the rest, end the turn and wait for the user to say what next.
            // Every tool call must have a result or the next API request fails, so the skipped ones get one too
            for (j, skipped) in calls[i..].iter().enumerate() {
                let content = if j == 0 {
                    "The user denied this action"
                } else {
                    "Not run: the user denied an earlier action"
                };
                let result = ToolResult {
                    call_id: skipped.id.clone(),
                    content: content.to_string(),
                    is_error: true,
                    images: Vec::new(),
                };
                emit(events, AgentEvent::ToolResult(result))?;
            }
            return Ok(false);
        }
        let last_task = host.tasks.last_id();
        emit(events, AgentEvent::ToolStart(call.id.clone()))?;
        let result = match opens.is_empty() {
            true => tools::run(call, host).await,
            false => {
                let host = Host {
                    sandbox: host.sandbox.with(opens),
                    ..host.clone()
                };
                tools::run(call, &host).await
            }
        };
        if tools::billed_web_call(call, &result) {
            emit(events, AgentEvent::WebRequest)?;
        }
        emit(events, AgentEvent::ToolResult(result))?;
        // The user said something and the command went to the background. The rest of the reply was meant for after the
        // command, and the user's message may change it: let the model decide again
        if let Some((_, true)) = host.tasks.of_call(&call.id, last_task) {
            for skipped in &calls[i + 1..] {
                let result = ToolResult {
                    call_id: skipped.id.clone(),
                    content: "Not run: the command before it was moved to the background when the user said \
                              something. Call it again if it is still right"
                        .to_string(),
                    is_error: true,
                    images: Vec::new(),
                };
                emit(events, AgentEvent::ToolResult(result))?;
            }
            return Ok(true);
        }
    }
    Ok(true)
}

async fn start_agent(call: &ToolCall, events: &Events) -> anyhow::Result<ToolResult> {
    emit(events, AgentEvent::ToolStart(call.id.clone()))?;
    let (reply, answer) = oneshot::channel();
    let started = AgentEvent::StartAgent {
        call: call.clone(),
        reply,
    };
    emit(events, started)?;
    let answer = answer.await.map_err(|_| anyhow!("the session is closed"))?;
    Ok(answered(call, answer))
}

/// Ask the user to open something. An error is that it stays closed
async fn access(
    call: &ToolCall,
    request: AccessRequest,
    events: &Events,
) -> anyhow::Result<ToolResult> {
    let (reply, answer) = oneshot::channel();
    let asked = AgentEvent::Access {
        call: call.clone(),
        request,
        reply,
    };
    emit(events, asked)?;
    let answer = answer.await.map_err(|_| anyhow!("the session is closed"))?;
    Ok(answered(call, answer))
}

fn answered(call: &ToolCall, answer: Result<String, String>) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        is_error: answer.is_err(),
        content: answer.unwrap_or_else(|error| format!("Error: {error}")),
        images: Vec::new(),
    }
}

/// Ask the user whether to run this tool call. If the UI closes without answering, treat it as denied
async fn ask(
    events: &Events,
    call: &ToolCall,
    reason: &'static str,
    opens: Vec<Opening>,
) -> anyhow::Result<bool> {
    let (reply, answer) = oneshot::channel();
    emit(
        events,
        AgentEvent::Approve {
            call: call.clone(),
            reason,
            opens,
            reply,
        },
    )?;
    Ok(answer.await.unwrap_or(false))
}

/// Send to the session. If it's already gone, stop working
fn emit(events: &Events, event: AgentEvent) -> anyhow::Result<()> {
    events
        .send(event)
        .map_err(|_| anyhow!("the session is closed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AssistantContent, UserContent};
    use serde_json::json;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// Every event sent so far
    fn drain(rx: &mut UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn tool_reply(stop: StopReason) -> AssistantMessage {
        AssistantMessage {
            stop,
            content: vec![
                AssistantContent::ToolCall(ToolCall {
                    id: "read".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "Cargo.toml"}),
                }),
                AssistantContent::ToolCall(ToolCall {
                    id: "write".into(),
                    name: "write_file".into(),
                    arguments: json!("{\"path\":"),
                }),
            ],
        }
    }

    #[tokio::test]
    async fn cutoff_skips_the_whole_batch_and_retries_with_results() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = tool_reply(StopReason::MaxTokens);
        let retry = handle_reply(reply, &Host::test(".").0, &tx, &mut 0, false)
            .await
            .unwrap();
        assert!(retry);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Reply(_))));
        for id in ["read", "write"] {
            let Ok(AgentEvent::ToolResult(result)) = rx.try_recv() else {
                panic!("missing result for {id}");
            };
            assert_eq!(result.call_id, id);
            assert!(result.is_error);
            assert!(result.content.contains("output limit"));
            assert!(result.content.contains("Retry with fewer calls"));
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn only_two_consecutive_cutoffs_are_retried() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut recoveries = 0;
        for _ in 0..2 {
            let reply = tool_reply(StopReason::MaxTokens);
            let retry = handle_reply(reply, &Host::test(".").0, &tx, &mut recoveries, false)
                .await
                .unwrap();
            assert!(retry);
        }
        let reply = tool_reply(StopReason::MaxTokens);
        let error = handle_reply(reply, &Host::test(".").0, &tx, &mut recoveries, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("kept hitting the output limit"));
        // The last reply still needs results.
        assert_eq!(
            drain(&mut rx)
                .into_iter()
                .filter(|e| matches!(e, AgentEvent::ToolResult(_)))
                .count(),
            6
        );
    }

    #[tokio::test]
    async fn complete_tool_reply_resets_cutoff_count() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut recoveries = 2;
        let mut reply = tool_reply(StopReason::ToolUse);
        reply.content.pop(); // Just the complete read_file call.
        let keep_going = handle_reply(reply, &Host::test(".").0, &tx, &mut recoveries, false)
            .await
            .unwrap();
        assert!(keep_going);
        assert_eq!(recoveries, 0);
    }

    #[tokio::test]
    async fn text_cutoff_sends_the_ui_notice_and_stops() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = AssistantMessage {
            stop: StopReason::MaxTokens,
            content: vec![AssistantContent::Text("half writ".into())],
        };
        let retry = handle_reply(reply, &Host::test(".").0, &tx, &mut 0, false)
            .await
            .unwrap();
        assert!(!retry);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Reply(r))
            if r.stop == StopReason::MaxTokens && r.text() == "half writ"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_reply_cut_off_by_a_full_window_runs_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = tool_reply(StopReason::ContextFull);
        let host = Host::test(".").0;
        // The session decides before the next request whether there is a way to go on
        assert!(
            handle_reply(reply, &host, &tx, &mut 0, false)
                .await
                .unwrap()
        );
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Reply(_))));
        for id in ["read", "write"] {
            assert!(matches!(rx.try_recv(), Ok(AgentEvent::ToolResult(r))
                if r.call_id == id && r.is_error && r.content.contains("window was full")));
        }
        assert!(rx.try_recv().is_err());

        let reply = AssistantMessage {
            stop: StopReason::ContextFull,
            content: vec![AssistantContent::Text("half writ".into())],
        };
        let error = handle_reply(reply, &host, &tx, &mut 0, false).await;
        assert_eq!(error.unwrap_err().to_string(), CUT_OFF_FULL);
    }

    #[tokio::test]
    async fn refusal_skips_calls_and_stops_without_retrying() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply = tool_reply(StopReason::Refusal);
        let retry = handle_reply(reply, &Host::test(".").0, &tx, &mut 0, false)
            .await
            .unwrap();
        assert!(!retry);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Reply(_))));
        for id in ["read", "write"] {
            assert!(matches!(rx.try_recv(), Ok(AgentEvent::ToolResult(r))
                if r.call_id == id && r.is_error && r.content.contains("refused")));
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn dry_run_failure_skips_approval() {
        let call = ToolCall {
            id: "call_1".to_string(),
            name: "edit_file".to_string(),
            arguments: json!({
                "path": "no/such/capy-test-file.rs",
                "edits": [{"old_string": "a", "new_string": "b"}],
            }),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let keep_going = run_calls(&[call], &Host::test(".").0, &tx).await.unwrap();
        assert!(keep_going);

        let events: Vec<_> = drain(&mut rx);
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::ToolResult(result) => {
                assert_eq!(result.call_id, "call_1");
                assert!(result.is_error);
                assert!(result.content.starts_with("Error: file not found:"));
            }
            AgentEvent::Approve { .. } => panic!("failed dry run should not ask for approval"),
            _ => panic!("unexpected event"),
        }
    }

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    #[tokio::test]
    async fn safe_calls_and_project_edits_run_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old\n").unwrap();
        let path = file.to_str().unwrap();
        let calls = [
            call(
                "echo",
                "bash",
                json!({"command": "echo hi && git status --short >/dev/null; true"}),
            ),
            call(
                "edit",
                "edit_file",
                json!({"path": path, "edits": [{"old_string": "old", "new_string": "new"}]}),
            ),
            call(
                "write",
                "write_file",
                json!({"path": dir.path().join("b/c.txt"), "content": "x"}),
            ),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let keep_going = run_calls(&calls, &Host::test(dir.path()).0, &tx)
            .await
            .unwrap();
        assert!(keep_going);
        let mut events: Vec<_> = drain(&mut rx);
        events.retain(|event| !matches!(event, AgentEvent::ToolStart(_)));
        assert_eq!(events.len(), 3);
        for (event, id) in events.iter().zip(["echo", "edit", "write"]) {
            match event {
                AgentEvent::ToolResult(r) => {
                    assert_eq!(r.call_id, id);
                    assert!(!r.is_error, "{id}: {}", r.content);
                }
                AgentEvent::Approve { .. } => panic!("{id} shouldn't ask"),
                _ => panic!("unexpected event"),
            }
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
        assert!(dir.path().join("b/c.txt").exists());
    }

    #[tokio::test]
    async fn a_risky_call_asks_with_its_reason_and_a_denial_ends_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        // Harmless even if it ran: the directory doesn't exist
        let target = dir.path().join("nothing-here");
        let command = format!("rm -rf {}", target.display());
        let calls = vec![
            call("risky", "bash", json!({"command": command})),
            call("after", "bash", json!({"command": "echo after"})),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = dir.path().to_path_buf();
        let task =
            tokio::spawn(async move { run_calls(&calls, &Host::test(root).0, &tx).await.unwrap() });
        // The agent waits for the answer; the UI side answers from here
        let (asked, reason, reply) = loop {
            match rx.try_recv() {
                Ok(AgentEvent::Approve {
                    call,
                    reason,
                    reply,
                    ..
                }) => break (call, reason, reply),
                Ok(_) => panic!("the risky call should ask first"),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        };
        assert_eq!(asked.id, "risky");
        assert_eq!(reason, "deletes files recursively");
        reply.send(false).unwrap();
        assert!(!task.await.unwrap());
        let results: Vec<_> = drain(&mut rx)
            .into_iter()
            .map(|event| match event {
                AgentEvent::ToolResult(r) => (r.call_id, r.content),
                _ => panic!("only results after the denial"),
            })
            .collect();
        assert_eq!(
            results,
            [
                (
                    "risky".to_string(),
                    "The user denied this action".to_string()
                ),
                (
                    "after".to_string(),
                    "Not run: the user denied an earlier action".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn an_edit_outside_the_workspace_asks() {
        let project = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let path = elsewhere.path().join("x.txt");
        let calls = vec![call(
            "w",
            "write_file",
            json!({"path": path, "content": "x"}),
        )];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = project.path().to_path_buf();
        let task =
            tokio::spawn(async move { run_calls(&calls, &Host::test(root).0, &tx).await.unwrap() });
        let reply = loop {
            match rx.try_recv() {
                Ok(AgentEvent::Approve { reason, reply, .. }) => {
                    assert_eq!(reason, "writes outside the workspace");
                    break reply;
                }
                Ok(_) => panic!("the write should ask first"),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        };
        // Allowed: it runs
        reply.send(true).unwrap();
        assert!(task.await.unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    }

    /// Really calls DeepSeek: needs the network and DEEPSEEK_API_KEY, and costs money, so it doesn't run normally.
    /// Run it by hand: cargo test live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_tool_loop() {
        let model = llm::find(llm::DEFAULT_MODEL).unwrap();
        let system = crate::prompt::SessionPrompt::capture()
            .unwrap()
            .render(model);
        let question = "Read Cargo.toml and tell me the package name. Answer with just the name.";
        let question = Message::User(vec![UserContent::Text(question.to_string())]);
        let mut history = vec![Arc::new(question)];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (host, _news) = Host::test(std::env::current_dir().unwrap());
        tokio::spawn(run_turn(model, None, system, host, tx));

        let mut used_tool = false;
        let mut answer = String::new();
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::Step(messages) => {
                    assert!(
                        messages
                            .send(Next::Go {
                                messages: history.clone(),
                                max_tokens: None,
                                closing: false,
                            })
                            .is_ok()
                    );
                }
                AgentEvent::RequestStart => println!("-> request the model"),
                AgentEvent::Stream(_)
                | AgentEvent::ToolStart(_)
                | AgentEvent::WebRequest
                | AgentEvent::StartAgent { .. }
                | AgentEvent::Retry(_)
                | AgentEvent::Answered
                | AgentEvent::GaveUp(_)
                | AgentEvent::Access { .. }
                | AgentEvent::Compacted(_)
                | AgentEvent::ForgetThinking
                | AgentEvent::TooLong => {}
                AgentEvent::Reply(reply) => {
                    for call in reply.tool_calls() {
                        println!("  call {}", tools::describe(call));
                    }
                    answer = reply.text();
                    history.push(Arc::new(Message::Assistant(reply)));
                }
                AgentEvent::ToolResult(result) => {
                    used_tool = true;
                    println!(
                        "  result {} bytes, is_error={}",
                        result.content.len(),
                        result.is_error
                    );
                    history.push(Arc::new(Message::ToolResult(result)));
                }
                AgentEvent::Approve { .. } => panic!("this question shouldn't need approval"),
                AgentEvent::Error(e) => panic!("error: {e}"),
                AgentEvent::Done => println!("✓ turn over"),
            }
        }
        println!("answer: {answer}");
        assert!(used_tool, "the model should read the file first");
        assert!(answer.contains("capy"));
    }
}
