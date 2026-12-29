//! What the user sees while capy waits to ask the provider again. session/tests/retry.rs has the session's side

use super::daemon_tests::{Shared, until};
use super::tests::*;
use super::*;
use crate::compact::Trigger;
use crate::llm::RetryInfo;
use crate::session::{CompactingInfo, EndReason, Event as SessionEvent, InProgress};
use serde_json::json;

fn event(app: &mut App, event: SessionEvent) {
    app.on_event(Envelope { seq: None, event });
}

fn info(wait_ms: u64) -> RetryInfo {
    RetryInfo {
        reason: "Claude is overloaded".into(),
        wait_ms,
        attempt: 3,
        of: 10,
    }
}

fn retry(wait_ms: u64) -> SessionEvent {
    SessionEvent::Retry {
        retry: Some(info(wait_ms)),
    }
}

fn started(kind: Option<TurnKind>) -> SessionEvent {
    SessionEvent::TurnStarted {
        turn: 1,
        model: "a/b".into(),
        effort: None,
        kind,
    }
}

const REQUEST: SessionEvent = SessionEvent::RequestStarted {
    turn: 1,
    request: 1,
};

/// The row with the warning sign
fn line(app: &mut App, width: u16) -> Option<String> {
    let rows = screen(app, width, 24);
    let row = rows.into_iter().find(|row| row.contains('⚠'))?;
    Some(row.trim().to_string())
}

#[test]
fn the_line_is_there_until_the_reply_comes() {
    let mut app = App::new().unwrap();
    event(&mut app, started(None));
    event(&mut app, REQUEST);
    // Minutes away, so that the test's own time doesn't show
    event(&mut app, retry(600_000));
    let shown = line(&mut app, 80).unwrap();
    assert!(
        shown.starts_with("⚠ Claude is overloaded · next try in "),
        "{shown}"
    );
    assert!(shown.ends_with(" (3 of 10) · Esc stops"), "{shown}");
    // It says all there is to say
    assert_eq!(app.status(), None);
    assert!(app.next_wakeup().unwrap() <= Duration::from_secs(1));
    let narrow = line(&mut app, 40).unwrap();
    assert!(narrow.starts_with("⚠ Claude is overloaded · "), "{narrow}");
    // Right above the box, or above what waits
    let above = |app: &mut App| {
        let rows = screen(app, 80, 24);
        let at = rows.iter().position(|row| row.contains('⚠')).unwrap();
        rows[at + 1].clone()
    };
    assert!(above(&mut app).starts_with('╭'));
    app.queue = vec![session::WaitingMessage {
        id: 1,
        mode: session::WaitMode::Steer,
        shown: "shorter".into(),
        held: false,
    }];
    assert!(above(&mut app).contains("steer  shorter"));
    // Hardly any room
    screen(&mut app, 20, 6);
    screen(&mut app, 4, 3);

    // The next try
    event(&mut app, retry(0));
    event(&mut app, REQUEST);
    assert_eq!(
        line(&mut app, 80).unwrap(),
        "⚠ Claude is overloaded · trying again (3 of 10) · Esc stops"
    );
    assert_eq!(app.status(), Some(Status::Phase(Phase::Waiting, 0)));
    event(&mut app, SessionEvent::Retry { retry: None });
    assert_eq!(line(&mut app, 80), None);
    assert!(app.messages.dump().is_empty());
}

#[test]
fn when_it_gives_up_it_says_what_to_do() {
    let mut app = App::new().unwrap();
    event(&mut app, started(None));
    event(&mut app, retry(600_000));
    event(
        &mut app,
        SessionEvent::TurnEnded {
            turn: 1,
            outcome: Outcome::Failed,
            error: Some("Can't reach Claude, and 10 more tries didn't help".into()),
            reason: Some(EndReason::Unavailable),
            changes: None,
        },
    );
    let text = screen(&mut app, 200, 24).join("\n");
    assert!(
        text.contains(
            "⚠ Can't reach Claude, and 10 more tries didn't help. Your message is still in the thread: \
             send “continue” to try again."
        ),
        "{text}"
    );
    assert!(!text.contains("next try"));
}

#[test]
fn a_client_that_attaches_goes_on_counting() {
    for (compacting, status) in [(false, None), (true, Some(Status::Compacting(8)))] {
        let mut app = App::new().unwrap();
        event(&mut app, started(compacting.then_some(TurnKind::Compact)));
        let progress = InProgress {
            turn: 1,
            request: None,
            elapsed_ms: 0,
            partial_text: String::new(),
            started_tools: Vec::new(),
            thinking: false,
            pending_approval: None,
            tool: None,
            compacting: compacting.then_some(CompactingInfo {
                trigger: Trigger::Manual,
                elapsed_ms: 8_100,
            }),
            retry: Some(info(600_000)),
        };
        let turn = Some(Box::new(progress.clone()));
        event(&mut app, SessionEvent::Synced { turn });
        assert!(line(&mut app, 80).unwrap().contains("next try in "));
        assert_eq!(app.status(), status);
        // It was away when the reply came
        let turn = Some(Box::new(InProgress {
            retry: None,
            ..progress
        }));
        event(&mut app, SessionEvent::Synced { turn });
        assert_eq!(line(&mut app, 80), None);
    }
}

#[test]
fn leaving_and_coming_back_during_the_wait_changes_nothing() {
    let shared = Shared::new(
        &[
            json!({"error": {"status": 429, "message": "Too fast", "retry_after": 300}}),
            json!({"events": [{"text": "Not reached"}]}),
        ],
        true,
    );
    let waits = |app: &mut App| line(app, 80).is_some_and(|line| line.contains("next try in"));
    let mut app = shared.app();
    typed(&mut app, "go");
    key(&mut app, KeyCode::Enter);
    until(&mut app, "the wait", waits);
    drop(app);
    let mut app = shared.app();
    until(&mut app, "the wait", waits);
    let shown = line(&mut app, 80).unwrap();
    assert!(shown.contains("test's rate limit is reached"), "{shown}");
    key(&mut app, KeyCode::Esc);
    until(&mut app, "the end", |app| app.running.is_none());
    let text = screen(&mut app, 80, 24).join("\n");
    assert!(
        text.contains("cancelled") && !text.contains("next try"),
        "{text}"
    );
}
