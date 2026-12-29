//! The session's part in sub-agents (subagent.rs, docs/design/subagents.md).
//!
//! In the thread's session: it starts them when the model calls `agent`, keeps their records, and counts what they use.
//! That a sub-agent ended reaches the model as the end of a command does (background.rs), with one difference: the turn
//! starts when all that were started in the same turn have ended.
//!
//! A turn that nobody can answer for (`capy -p`) doesn't end while its sub-agents run: the process would end with it. It
//! waits for them, and the model goes on with their reports in the same turn ([`Session::needs_agents`]).
//!
//! In a sub-agent's own session: [`Child`] ends its work at a limit.

use super::{ApprovalPolicy, Config, Event, Outcome, Session, TaskInfo};
use crate::agent::Next;
use crate::llm::{ToolCall, UserContent};
use crate::prompt;
use crate::sandbox::Ask;
use crate::skills::SkillCatalog;
use crate::subagent::{self, AgentInfo, Limit, Role};
use crate::tasks::{StoppedBy, TaskState};
use crate::thread::RecordBody;
use crate::thread::journal::UserMessage;
use crate::tools::{self, Kit};

/// What a sub-agent's session knows of itself
pub(super) struct Child {
    pub role: Role,
    /// Requests of the turns before this one
    pub before: u32,
    /// How many requests it had made when it was told to write its report
    told_at: Option<u32>,
}

impl Child {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            before: 0,
            told_at: None,
        }
    }
}

impl Session {
    /// Which tools the running turn has
    pub(super) fn kit(&self) -> Kit {
        let policy = self.running.as_ref().map_or(self.approval, |r| r.policy);
        match (&self.child, policy) {
            (Some(_), _) => Kit::Explore,
            (None, ApprovalPolicy::Ask) => Kit::Full(self.registry, self.running_model()),
            (None, _) => Kit::Print(self.registry, self.running_model()),
        }
    }

    /// The running turn's system prompt
    pub(super) fn system(&self) -> String {
        let mut system = self.prompt.render(self.running_model());
        if self.kit().agents().is_some() {
            system.push_str(tools::AGENT_GUIDE);
        }
        if self.sandbox.is_on() {
            system = prompt::with_sandbox(system);
        }
        system
    }

    /// The model calls `agent`. The answer is the call's result
    pub(super) fn start_agent(&mut self, call: &ToolCall) -> Result<String, String> {
        // It isn't offered otherwise. Nothing may get here another way
        if self.kit().agents().is_none() {
            return Err(format!("no tool named {}", tools::AGENT));
        }
        let args = tools::parse_agent(&call.arguments).map_err(|e| format!("{e:#}"))?;
        let running = self.background.tasks.agents();
        if running.len() >= subagent::MAX_RUNNING {
            let names: Vec<String> = running
                .iter()
                .map(|task| format!("{} ({})", task.id, task.command))
                .collect();
            return Err(format!(
                "{} agents are running already, which is the most there can be: {}. Nothing was started. Go on when \
                 their reports are there",
                running.len(),
                names.join(", ")
            ));
        }
        if self.background.agents_alone >= subagent::MAX_UNASKED {
            return Err(format!(
                "{} agents were started since the user last wrote something, which is the most there can be. Nothing was \
                 started. Tell the user what is still to do, and go on when they answer",
                subagent::MAX_UNASKED
            ));
        }
        let Some(turn) = &self.running else {
            return Err("the turn is over".into());
        };
        let (number, thread_model, thread_effort) = (turn.turn, turn.model, turn.effort);
        let model = match &args.model {
            Some(name) => subagent::choose(self.registry, thread_model, name)?,
            None => thread_model,
        };
        let other = model.name() != thread_model.name();
        let effort = match other {
            true => self.effort_for(model),
            false => thread_effort,
        };
        let info = AgentInfo {
            kind: subagent::EXPLORE.to_string(),
            model: model.name(),
            effort: effort.map(str::to_string),
            other_model: other,
            turn: number,
            ..AgentInfo::default()
        };
        self.background.agents_alone += 1;
        let tasks = self.background.tasks.clone();
        let (task, dir, stop) = tasks.add_agent(&call.id, &args.title, info);
        let id = task.id;
        self.background.agents.push((id, number));
        self.record(RecordBody::AgentStarted(task));

        let prompt = self.prompt.for_agent(subagent::EXPLORE_PROMPT);
        let mut config = Config::new(self.registry, prompt, SkillCatalog::default());
        config.model = model;
        config.effort = effort;
        // Nothing it has asks. If something did, nobody would answer
        config.approval = ApprovalPolicy::DenyContinue;
        config.compaction = self.compaction;
        let store = self.thread.store.as_ref();
        config.store = store.zip(dir).map(|(store, dir)| store.nested(dir));
        config.sandbox = self.sandbox.asking(Ask::Report);
        config.role = Some(Role {
            title: args.title,
            limits: self.agent_limits,
            reached: Default::default(),
        });
        tokio::spawn(subagent::run(tasks, id, config, args.prompt, stop));
        Ok(tools::agent_started(
            id,
            other.then(|| model.name()).as_deref(),
        ))
    }

    /// A sub-agent ended: record it, and see whether the model should hear of it now
    pub(super) fn agent_ended(&mut self, task: TaskInfo, report: String) {
        self.activity += 1;
        self.background.agents.retain(|(id, _)| *id != task.id);
        self.background.ended(&task);
        self.record(RecordBody::AgentEnded { task, report });
        if self.agents_wake() {
            self.background.wake_soon();
        }
        let waits = self.running.as_ref().is_some_and(|turn| turn.waits);
        if waits && !self.agents_run() {
            self.start_run();
        }
    }

    /// Whether a sub-agent that the running turn started still runs. In a thread that others use too, there may be more
    fn agents_run(&self) -> bool {
        let turn = self.running.as_ref().map(|running| running.turn);
        let mut agents = self.background.agents.iter();
        agents.any(|(_, started_in)| Some(*started_in) == turn)
    }

    /// The model ended its reply. Does the turn have to go on because of its sub-agents? They still run, or the model
    /// hasn't got their reports yet. Only without a user: with one, their reports start a turn of their own
    pub(super) fn needs_agents(&self) -> bool {
        let Some(running) = &self.running else {
            return false;
        };
        if running.policy == ApprovalPolicy::Ask || self.child.is_some() {
            return false;
        }
        let tasks = &self.background.tasks;
        let of_turn = |task: TaskInfo| turn_of(&task) == Some(running.turn);
        let mut untold = self.background.untold.iter();
        self.agents_run() || untold.any(|&id| tasks.get(id).is_some_and(of_turn))
    }

    /// Wait for the sub-agents, or let the model go on if they have all ended
    pub(super) fn go_on_with_agents(&mut self) {
        // Another window may have said something meanwhile: that is no reason to wait
        let waits = self.agents_run() && !self.waiting.steers();
        if let Some(running) = &mut self.running {
            running.handle = None;
            running.waits = waits;
        }
        if !waits {
            self.start_run();
        }
    }

    /// A turn that would have waited for its sub-agents ends another way: they end first, so that what they used is
    /// counted in it
    pub(super) async fn stop_agents(&mut self, outcome: Outcome) {
        let Some(running) = &mut self.running else {
            return;
        };
        running.waits = false;
        if running.policy == ApprovalPolicy::Ask || self.child.is_some() {
            return;
        }
        let by = match outcome {
            Outcome::Cancelled => StoppedBy::User,
            _ => StoppedBy::Quit,
        };
        let turn = running.turn;
        self.background.tasks.stop_agents(turn, by).await;
        self.drain_tasks();
    }

    /// Whether the ends of sub-agents that the model hasn't heard of are a reason for a turn: some ended by themselves,
    /// and no other that was started in the same turn still runs
    fn agents_wake(&self) -> bool {
        let tasks = &self.background.tasks;
        let running: Vec<Option<u64>> = tasks.agents().iter().map(turn_of).collect();
        let untold = self.background.untold.iter();
        self.approval == ApprovalPolicy::Ask
            && untold.filter_map(|&id| tasks.get(id)).any(|task| {
                task.agent.is_some()
                    && task.state == TaskState::Finished
                    && task.id > self.background.quiet
                    && !running.contains(&turn_of(&task))
            })
    }

    /// A sub-agent's session, before its next request: is it at a limit? None: go on. Its calls don't run any more once
    /// it was told so, and if it doesn't write its report after that, it ends without one
    pub(super) fn agent_limit(&mut self) -> Option<Next> {
        let (Some(child), Some(running)) = (&mut self.child, &self.running) else {
            return None;
        };
        let requests = child.before + running.requests;
        let limits = child.role.limits;
        let limit = match child.told_at {
            Some(at) if requests > at + subagent::LAST_REQUESTS => return Some(Next::Stop),
            Some(_) => return None,
            None if requests >= limits.requests => Limit::Requests,
            None if self.started.elapsed() >= limits.time => Limit::Time,
            None => return None,
        };
        child.told_at = Some(requests);
        let _ = child.role.reached.set(limit);
        let limit = subagent::limit_words(limit, &limits);
        let text = format!(
            "[This message is from capy, not from the user]\n\nYou have reached {limit}. No more tool calls run. Write \
             your report now with what you know, and say what you didn't get to."
        );
        let message = UserMessage {
            turn: self.turns,
            client_msg_id: None,
            shown: text.clone(),
            content: Vec::new(),
            waiting: None,
            tasks: Vec::new(),
            commands: Vec::new(),
            from_capy: true,
            note: false,
        };
        self.add_message(message, vec![UserContent::Text(text)]);
        None
    }

    /// A sub-agent that was told to write its report
    pub(super) fn is_closing(&self) -> bool {
        let child = self.child.as_ref();
        child.is_some_and(|child| child.told_at.is_some())
    }

    /// What the model is told about a sub-agent that ended, and the same in short for the screen
    pub(super) fn tell_about_agent(&self, task: &TaskInfo) -> (String, String) {
        let outcome = task.outcome();
        let report = self.background.tasks.report(task.id).unwrap_or_default();
        let whole = task.state == TaskState::Finished
            && task.agent.as_ref().is_some_and(|a| a.error.is_none());
        let text = match (report.is_empty(), whole) {
            (true, _) => "It had written nothing yet.".to_string(),
            (_, true) => format!("Its report:\n{}", subagent::cut_report(&report, task.id)),
            (_, false) => format!(
                "The last thing it wrote, which is not a report:\n{}",
                subagent::cut_report(&report, task.id)
            ),
        };
        (
            format!(
                "Agent {} {outcome}.\nTitle: {}\n{text}",
                task.id, task.command
            ),
            format!("Agent {} {outcome}", task.id),
        )
    }

    /// The turn that a sub-agent's usage is recorded under
    pub(super) fn turn_of_agent(&self, id: u64) -> u64 {
        let task = self.background.tasks.get(id);
        let turn = task.and_then(|task| Some(task.agent?.turn));
        turn.unwrap_or(self.turns)
    }

    pub(super) fn agent_progress(&mut self, task: TaskInfo) {
        // One that ended meanwhile has said so already, or is about to
        self.emit(Event::TaskProgress { task });
    }

    /// For the checkpoint of a compaction: those that run, and the last ones that ended
    pub(super) fn agents_so_far(&self) -> Vec<String> {
        const ENDED: usize = 10;
        let tasks = self.background.tasks.list();
        let agents: Vec<&TaskInfo> = tasks.iter().filter(|task| task.agent.is_some()).collect();
        let over = |task: &&&TaskInfo| task.state != TaskState::Running;
        let mut skip = agents.iter().filter(over).count().saturating_sub(ENDED);
        let mut lines = Vec::new();
        for task in &agents {
            if over(&task) && skip > 0 {
                skip -= 1;
                continue;
            }
            let kind = task.agent.as_ref().map_or("", |agent| &agent.kind);
            let title = &task.command;
            lines.push(format!(
                "- Agent {} ({kind}) {}: {title}",
                task.id,
                task.outcome()
            ));
        }
        lines
    }

    /// The user stopped the turn: sub-agents go on, but their ends start nothing until the user writes again
    pub(super) fn hush_agents(&mut self) {
        self.background.quiet = self.background.tasks.last_id();
    }
}

/// The turn that started this sub-agent
fn turn_of(task: &TaskInfo) -> Option<u64> {
    task.agent.as_ref().map(|agent| agent.turn)
}
