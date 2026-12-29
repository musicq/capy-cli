//! What the user sees of a compaction. The session's events are given by hand; session/tests/compaction.rs has the
//! session's side, and tests/thin_client.rs the real binary

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;

use super::tests::*;
use super::theme::{ERROR, WARNING};
use super::*;
use crate::compact::Trigger;
use crate::session::{CompactingInfo, Event as SessionEvent, InProgress};

fn event(app: &mut App, event: SessionEvent) {
    app.on_event(Envelope { seq: None, event });
}

fn turn(app: &mut App, kind: Option<TurnKind>) {
    let started = SessionEvent::TurnStarted {
        turn: 2,
        model: "a/b".into(),
        effort: None,
        kind,
    };
    event(app, started);
}

fn ended(app: &mut App, outcome: Outcome, error: Option<&str>) {
    let ended = SessionEvent::TurnEnded {
        reason: None,
        turn: 2,
        outcome,
        error: error.map(str::to_string),
        changes: None,
    };
    event(app, ended);
}

fn compacting(app: &mut App) {
    turn(app, Some(TurnKind::Compact));
    let started = SessionEvent::CompactionStarted {
        trigger: Trigger::Manual,
        tokens_before: 680_000,
    };
    event(app, started);
}

fn compacted(trigger: Trigger, focus: Option<&str>) -> SessionEvent {
    SessionEvent::Compacted {
        trigger,
        focus: focus.map(str::to_string),
        summary: "## Goal\nRate-limit the login\n\n## Next step\nSend the header".into(),
        tokens_before: 680_400,
        tokens_after: 38_200,
    }
}

/// The colour of the first cell of this text on a screen of 80 by 24
fn colour_of(app: &mut App, text: &str) -> Color {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let first = text.chars().next().unwrap().to_string();
    for y in 0..24 {
        let row: String = (0..80).map(|x| buffer[(x, y)].symbol()).collect();
        if let Some(at) = row.find(text) {
            let x = row[..at].chars().count() as u16;
            assert_eq!(buffer[(x, y)].symbol(), first);
            return buffer[(x, y)].fg;
        }
    }
    panic!("{text} isn't on screen");
}

#[test]
fn it_shows_that_it_runs() {
    let mut app = App::new().unwrap();
    compacting(&mut app);
    let rows = screen(&mut app, 80, 24);
    let top = &rows[19];
    assert!(top.contains("─ ✻ compacting 0s · esc to cancel ─"), "{top}");
    assert_eq!(app.status(), Some(Status::Compacting(0)));
    assert!(app.next_wakeup().unwrap() <= Duration::from_secs(1));

    event(&mut app, compacted(Trigger::Manual, None));
    ended(&mut app, Outcome::Completed, None);
    assert_eq!(app.status(), None);
    assert!(app.running.is_none());
    assert!(!screen(&mut app, 80, 24)[19].contains("compacting"));
}

#[test]
fn an_automatic_one_goes_back_to_waiting() {
    let mut app = App::new().unwrap();
    turn(&mut app, None);
    let started = SessionEvent::CompactionStarted {
        trigger: Trigger::Auto,
        tokens_before: 812_000,
    };
    event(&mut app, started);
    let rows = screen(&mut app, 80, 24);
    assert!(rows[19].contains("✻ compacting 0s"));
    event(&mut app, compacted(Trigger::Auto, None));
    let request = SessionEvent::RequestStarted {
        turn: 2,
        request: 4,
    };
    event(&mut app, request);
    assert_eq!(app.status(), Some(Status::Phase(Phase::Waiting, 0)));
    let text = screen(&mut app, 80, 24).join("\n");
    assert!(
        text.contains("▸ Compacted automatically · 680k → ~38k tokens"),
        "{text}"
    );
}

#[test]
fn the_line_is_as_wide_as_the_text_and_opens() {
    let mut app = App::new().unwrap();
    event(&mut app, compacted(Trigger::Manual, Some("the login")));
    let rows = screen(&mut app, 80, 24);
    let at = row_of(&rows, "Compacted");
    let line = rows[at as usize].trim();
    assert!(line.starts_with("───") && line.ends_with("───"), "{line}");
    assert!(
        line.contains("── ▸ Compacted · 680k → ~38k tokens ──"),
        "{line}"
    );
    let (left, right) = line.split_once('▸').unwrap();
    let rules = |part: &str| part.chars().filter(|&c| c == '─').count();
    assert!(rules(left).abs_diff(rules(right)) <= 1, "{line}");
    assert_eq!(colour_of(&mut app, "▸ Compacted"), ACCENT);
    assert!(!rows.join("\n").contains("Rate-limit"));

    // A click opens it, another one closes it
    click(&mut app, 40, at);
    let rows = screen(&mut app, 80, 24);
    let text = rows.join("\n");
    assert!(text.contains("▾ Compacted"), "{text}");
    for part in [
        "Focus: the login",
        "Goal",
        "Rate-limit the login",
        "Send the header",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let open = app.messages.view();
    assert_eq!(open.summaries, [0]);
    click(&mut app, 40, row_of(&rows, "▾ Compacted"));
    assert!(!screen(&mut app, 80, 24).join("\n").contains("Rate-limit"));
    // Another process shows it open again
    app.messages.restore_view(&open);
    assert!(screen(&mut app, 80, 24).join("\n").contains("Rate-limit"));

    // Too narrow for a line: the words stay
    let text = screen(&mut app, 24, 24).join("\n");
    assert!(text.contains("▾ Compacted · 680k"), "{text}");
    assert!(text.contains("→ ~38k tokens"), "{text}");
}

#[test]
fn what_went_wrong_is_one_line() {
    for (outcome, error, shown) in [
        (
            Outcome::Cancelled,
            None,
            "⚠ Compaction cancelled. Nothing changed.",
        ),
        (
            Outcome::Failed,
            Some("the network request timed out"),
            "⚠ Compaction failed: the network request timed out. Nothing changed.",
        ),
        (
            Outcome::Interrupted,
            None,
            "⚠ Compaction interrupted: capy stopped before it finished. Nothing changed.",
        ),
    ] {
        let mut app = App::new().unwrap();
        compacting(&mut app);
        ended(&mut app, outcome, error);
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains(shown), "{text}");
        assert_eq!(app.messages.dump().len(), 1);
        assert_eq!(colour_of(&mut app, "⚠ Compaction"), WARNING);
        assert_ne!(WARNING, ERROR);
        assert_eq!(app.status(), None);
    }
}

#[test]
fn a_client_that_attaches_shows_the_time_so_far() {
    let mut app = App::new().unwrap();
    turn(&mut app, Some(TurnKind::Compact));
    let progress = InProgress {
        turn: 2,
        request: None,
        elapsed_ms: 0,
        partial_text: String::new(),
        started_tools: Vec::new(),
        thinking: false,
        pending_approval: None,
        tool: None,
        compacting: Some(CompactingInfo {
            trigger: Trigger::Manual,
            elapsed_ms: 8_100,
        }),
        retry: None,
    };
    let turn = Some(Box::new(progress));
    event(&mut app, SessionEvent::Synced { turn });
    assert_eq!(app.status(), Some(Status::Compacting(8)));
}

#[test]
fn a_client_that_attaches_sees_what_the_request_does() {
    for (thinking, text, tools, phase) in [
        (false, "", vec![], Phase::Waiting),
        (true, "", vec![], Phase::Thinking),
        (true, "Let me", vec![], Phase::Writing),
        (
            true,
            "Let me",
            vec!["ls".to_string()],
            Phase::Calling("ls".into()),
        ),
    ] {
        let mut app = App::new().unwrap();
        turn(&mut app, None);
        let progress = InProgress {
            turn: 2,
            request: Some(1),
            elapsed_ms: 3_200,
            partial_text: text.into(),
            started_tools: tools,
            thinking,
            pending_approval: None,
            tool: None,
            compacting: None,
            retry: None,
        };
        let turn = Some(Box::new(progress));
        event(&mut app, SessionEvent::Synced { turn });
        assert_eq!(app.status(), Some(Status::Phase(phase, 3)));
    }
}

#[test]
fn the_command_says_why_it_cannot_run_in_the_palette() {
    let mut app = App::new().unwrap();
    typed(&mut app, "/compact");
    key(&mut app, KeyCode::Enter);
    assert!(
        note(&mut app).contains("Nothing to compact yet"),
        "{}",
        note(&mut app)
    );
    // The process is older than this
    app.capabilities.retain(|c| c != "compact");
    let error = app.compact(None).unwrap_err();
    assert!(
        error.starts_with("This thread's background process is an older capy that can't compact.")
    );
    let mut app = App::new().unwrap();
    typed(&mut app, "/compact");
    turn(&mut app, None);
    key(&mut app, KeyCode::Enter);
    assert!(note(&mut app).contains("Wait until this reply finishes"));
}

#[test]
fn a_conversation_that_does_not_fit_says_what_to_do_in_red() {
    let mut app = App::new().unwrap();
    for (error, shown) in [
        (
            "This conversation no longer fits claude-opus-5-5's context window, and compacting it didn't help. \
             Use /model for a model with a larger window, or /new.",
            "⚠ This conversation no longer fits claude-opus-5-5's context window, and",
        ),
        (
            crate::agent::CUT_OFF_FULL,
            "⚠ The reply was cut off: the context window is full",
        ),
    ] {
        turn(&mut app, None);
        let failed = SessionEvent::TurnEnded {
            turn: 2,
            outcome: Outcome::Failed,
            error: Some(error.into()),
            reason: Some(session::EndReason::ContextFull),
            changes: None,
        };
        event(&mut app, failed);
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains(shown), "{text}");
        assert!(!text.contains("request failed"), "{text}");
        assert_eq!(colour_of(&mut app, &shown[..12]), ERROR);
    }
}

#[test]
fn a_notice_about_it_is_a_warning_and_the_turn_goes_on() {
    let mut app = App::new().unwrap();
    turn(&mut app, None);
    let notice = SessionEvent::Notice {
        level: Level::Warn,
        show: Show::Message,
        text: "⚠ Couldn't compact: the network request timed out. Going on without it.".into(),
    };
    event(&mut app, notice);
    assert!(app.running.is_some());
    assert_eq!(colour_of(&mut app, "⚠ Couldn't"), WARNING);
}

#[test]
fn the_border_leaves_how_full_the_window_is_to_the_card() {
    let mut app = App::new().unwrap();
    let usage = SessionEvent::Usage {
        model: "a/b".into(),
        id: "b".into(),
        usage: Usage {
            input: 2_400_000,
            ..Usage::default()
        },
        web_requests: 0,
        price: Price::default(),
        agent: None,
    };
    event(&mut app, usage);
    let context = SessionEvent::Context(session::ContextInfo {
        used: 680_000,
        estimated: false,
        window: Some(1_000_000),
        at: Some(80),
    });
    event(&mut app, context);
    // No price: the tokens stand in for the cost
    let top = screen(&mut app, 80, 24)[19].clone();
    assert!(top.contains("─ 2.4M tokens ─ deepseek flash"), "{top}");
    assert!(!top.contains("68%"), "{top}");
    assert_eq!(app.usage_meter.context.unwrap().used, 680_000);
}

#[test]
fn a_summary_opened_at_the_bottom_scrolls_into_view() {
    let mut app = App::new().unwrap();
    for i in 0..40 {
        app.messages.push(Role::User, format!("message {i}"));
    }
    event(&mut app, compacted(Trigger::Manual, None));
    let rows = screen(&mut app, 80, 24);
    click(&mut app, 40, row_of(&rows, "▸ Compacted"));
    let rows = screen(&mut app, 80, 24);
    let last = row_of(&rows, "Send the header");
    assert!(row_of(&rows, "▾ Compacted") < last);
    // Closing it leaves the line where it can be seen
    click(&mut app, 40, row_of(&rows, "▾ Compacted"));
    assert!(screen(&mut app, 80, 24).join("\n").contains("▸ Compacted"));

    // One that is higher than the screen starts at the top
    let long = SessionEvent::Compacted {
        trigger: Trigger::Manual,
        focus: None,
        summary: "a line\n\n".repeat(40),
        tokens_before: 90_000,
        tokens_after: 9_000,
    };
    event(&mut app, long);
    let rows = screen(&mut app, 80, 24);
    click(&mut app, 40, row_of(&rows, "▸ Compacted · 90k"));
    let rows = screen(&mut app, 80, 24);
    assert!(row_of(&rows, "▾ Compacted · 90k") <= 1, "{rows:#?}");
}
