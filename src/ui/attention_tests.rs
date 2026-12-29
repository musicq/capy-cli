//! What the App tells the user who is in another window. attention.rs has the tests of the rules themselves

use super::*;
use crate::session::{AnsweredBy, Event as SessionEvent};

fn event(app: &mut App, seq: Option<u64>, event: SessionEvent) {
    app.on_event(Envelope { seq, event });
}

const STARTED: SessionEvent = SessionEvent::TurnStarted {
    turn: 1,
    model: String::new(),
    effort: None,
    kind: None,
};

fn ended(outcome: Outcome) -> SessionEvent {
    SessionEvent::TurnEnded {
        turn: 1,
        outcome,
        error: None,
        reason: None,
        changes: None,
    }
}

/// An App whose window isn't in front
fn away() -> App {
    let mut app = App::new().unwrap();
    app.attention = Attention::new(llm::TuiConfig::default(), Channel::Text);
    app.adopt();
    app.attention.front(false);
    app
}

/// The notification at this time
fn told(app: &mut App, at: Instant) -> Option<String> {
    let said = app.news(at);
    let (_, text) = said.split_once("\x1b]9;")?;
    Some(text.strip_suffix("\x1b\\").unwrap().to_string())
}

/// A turn that began long ago and ends now
fn long_turn(app: &mut App, end: SessionEvent) -> Option<String> {
    let now = Instant::now();
    event(app, None, STARTED);
    assert_eq!(
        told(app, now.checked_sub(Duration::from_secs(60)).unwrap()),
        None
    );
    event(app, None, end);
    assert_eq!(told(app, Instant::now()), None);
    // Nothing else would wake the loop
    assert!(app.next_wakeup().unwrap() <= Duration::from_secs(1));
    told(app, Instant::now() + Duration::from_secs(1))
}

#[test]
fn the_end_of_a_turn_is_told_unless_the_user_ended_it() {
    let mut app = away();
    let project = &app.client.snapshot.project_dir;
    let project = attention::project_name(project, app.home.as_deref());
    let done = Some(format!("{project}: done"));
    let failed = Some(format!("{project}: failed"));
    for (outcome, expected) in [
        (Outcome::Completed, &done),
        (Outcome::Failed, &failed),
        (Outcome::Interrupted, &failed),
        (Outcome::Cancelled, &None),
    ] {
        assert_eq!(&long_turn(&mut app, ended(outcome)), expected);
    }
    // Its process is gone
    event(&mut app, None, STARTED);
    let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
    app.news(long_ago.unwrap());
    app.on_down(Down::Gone);
    let later = Instant::now() + Duration::from_secs(1);
    assert_eq!(told(&mut app, later), failed);
}

#[test]
fn old_turns_are_not_told() {
    let mut app = away();
    app.replayed_until = Some(9);
    event(&mut app, Some(4), STARTED);
    let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
    app.news(long_ago.unwrap());
    event(&mut app, Some(9), ended(Outcome::Completed));
    let later = Instant::now() + Duration::from_secs(1);
    assert_eq!(told(&mut app, later), None);
}

#[test]
fn a_question_is_told_with_its_first_line() {
    let ask = |id: u64, title: &str, access: Option<session::AccessAsk>| {
        SessionEvent::ApprovalRequested(ApprovalInfo {
            approval_id: id,
            title: title.into(),
            access,
            ..ApprovalInfo::default()
        })
    };
    let mut app = away();
    event(&mut app, None, STARTED);
    event(&mut app, None, ask(1, "bash  git push origin main …", None));
    let text = told(&mut app, Instant::now()).unwrap();
    assert!(
        text.ends_with(" needs you: git push origin main …"),
        "{text}"
    );
    assert_eq!(told(&mut app, Instant::now()), None);

    let answered = SessionEvent::ApprovalResolved {
        approval_id: 1,
        call_id: String::new(),
        allowed: true,
        by: AnsweredBy::Client,
    };
    event(&mut app, None, answered);
    let access = session::AccessAsk {
        what: "~/.ssh/config".into(),
        write: false,
        reason: None,
        opens: None,
        project: false,
    };
    event(
        &mut app,
        None,
        ask(2, "access  ~/.ssh/config", Some(access)),
    );
    let text = told(&mut app, Instant::now()).unwrap();
    assert!(text.ends_with(" needs you: Read ~/.ssh/config"), "{text}");
}
