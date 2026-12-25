//! `/undo` and `/redo`: the files, through real turns

use std::fs;
use std::path::PathBuf;

use super::background::says;
use super::waiting::Gate;
use super::*;
use crate::session::undo::How;
use crate::thread::RecordBody;
use crate::undo::disk::TEMP;

/// A project of its own, a store next to it, and a model that knows what it does
pub(super) struct Project {
    dir: tempfile::TempDir,
    pub root: PathBuf,
    pub store: ThreadStore,
}

impl Project {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("project");
        fs::create_dir(&root).unwrap();
        let store = ThreadStore::new(Home::new(dir.path().join("capy")));
        Self { dir, root, store }
    }

    pub fn config(&self, model: &'static Model) -> Config {
        let mut config = in_store(model, &self.store);
        config.prompt = SessionPrompt::capture_in(self.root.clone()).unwrap();
        config.approval = ApprovalPolicy::Allow;
        config
    }

    pub fn start(&self, lines: &[serde_json::Value]) -> (Harness, &'static Model) {
        let model = leak(scripted::model(&script(lines)).unwrap());
        (Harness::new(self.config(model)), model)
    }

    pub fn reopen(&self, model: &'static Model, id: ThreadId) -> Harness {
        let mut config = self.config(model);
        config.resume = Some(open(&self.store, id).unwrap());
        Harness::new(config)
    }

    pub fn id(&self) -> ThreadId {
        self.store.list().unwrap()[0].meta.id
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn put(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// None: it isn't there
    pub fn text(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.path(name)).ok()
    }

    pub fn write(&self, name: &str, text: &str) -> serde_json::Value {
        call(
            "write_file",
            json!({"path": self.path(name), "content": text}),
        )
    }

    pub fn edit(&self, name: &str, old: &str, new: &str) -> serde_json::Value {
        let edits = json!([{"old_string": old, "new_string": new}]);
        call(
            "edit_file",
            json!({"path": self.path(name), "edits": edits}),
        )
    }

    /// Nothing of capy's own is left in the project
    pub fn is_tidy(&self) -> bool {
        let entries = fs::read_dir(&self.root).unwrap().flatten();
        entries
            .map(|entry| entry.file_name().into_string().unwrap())
            .all(|name| !name.starts_with(TEMP))
    }
}

/// One reply with a call, each with another id
pub(super) fn call(name: &str, arguments: serde_json::Value) -> serde_json::Value {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = format!("call{}", NEXT.fetch_add(1, Ordering::Relaxed));
    json!({"tool_call": {"id": id, "name": name, "arguments": arguments}})
}

pub(super) fn reply(events: &[serde_json::Value]) -> serde_json::Value {
    json!({"events": events})
}

pub(super) fn files(preview: &UndoPreview) -> Vec<(&str, How)> {
    let files = preview.files.iter();
    files.map(|file| (file.path.as_str(), file.how)).collect()
}

pub(super) fn stays(preview: &UndoPreview) -> Vec<(&str, &str)> {
    let stays = preview.stays.iter();
    stays
        .map(|file| (file.path.as_str(), file.why.as_str()))
        .collect()
}

#[test]
fn what_the_file_tools_did_goes_back_and_forth() {
    let p = Project::new();
    p.put("a.rs", "one\ntwo\n");
    p.put("both.rs", "mine\n");
    p.put(".gitignore", ".env\n");
    p.put(".env", "KEY=1\n");
    let elsewhere = p.dir.path().join("elsewhere.txt");
    fs::write(&elsewhere, "far\n").unwrap();
    let (mut h, model) = p.start(&[
        reply(&[
            p.edit("a.rs", "two", "2"),
            p.write("src/deep/new.rs", "new\n"),
            p.edit(".env", "KEY=1", "KEY=2"),
            p.edit("both.rs", "mine", "capy's"),
            call(
                "write_file",
                json!({"path": elsewhere, "content": "near\n"}),
            ),
        ]),
        reply(&[p.edit("a.rs", "one", "1")]),
        says("Done."),
    ]);
    h.say("change them");
    let changed = p.text("a.rs");
    assert_eq!(changed.as_deref(), Some("1\n2\n"));
    p.put("both.rs", "capy's\nand mine\n");

    let preview = h.preview();
    let far = elsewhere.canonicalize().unwrap().display().to_string();
    let mut expected = vec![
        (".env", How::Back),
        ("a.rs", How::Back),
        ("src/deep/new.rs", How::Gone),
        (far.as_str(), How::Back),
    ];
    expected.sort_by_key(|(path, _)| *path);
    let mut found = files(&preview);
    found.sort_by_key(|(path, _)| *path);
    assert_eq!(found, expected);
    assert_eq!(stays(&preview), [("both.rs", "you changed it too")]);
    assert!(!preview.unchecked && preview.unrecorded.is_none());

    assert_eq!(h.undo().0, "change them");
    assert_eq!(p.text("a.rs").as_deref(), Some("one\ntwo\n"));
    assert_eq!(p.text(".env").as_deref(), Some("KEY=1\n"));
    assert_eq!(p.text("both.rs").as_deref(), Some("capy's\nand mine\n"));
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "far\n");
    // With the folders that were made for it
    assert!(!p.path("src").exists());
    let events = h.until(|event| matches!(event, Event::TurnsUndone { .. }));
    let Some(Event::TurnsUndone { did, .. }) = events.last() else {
        panic!()
    };
    assert_eq!((did.back, did.gone, did.stays.len()), (3, 1, 1));

    // After a restart
    let id = p.id();
    h.close();
    let mut h = p.reopen(model, id);
    h.redo();
    assert_eq!(p.text("a.rs"), changed);
    assert_eq!(p.text("src/deep/new.rs").as_deref(), Some("new\n"));
    assert_eq!(p.text(".env").as_deref(), Some("KEY=2\n"));
    assert_eq!(p.text("both.rs").as_deref(), Some("capy's\nand mine\n"));
    // And once more
    h.undo();
    assert_eq!(p.text("a.rs").as_deref(), Some("one\ntwo\n"));
    assert!(p.is_tidy());
}

#[test]
fn undo_twice_goes_back_two_messages() {
    let p = Project::new();
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "first\n")]),
        says("1"),
        reply(&[p.write("a", "second\n")]),
        says("2"),
        reply(&[p.write("a", "third\n")]),
        says("3"),
    ]);
    h.say("one");
    h.say("two");
    h.undo();
    assert_eq!(p.text("a").as_deref(), Some("first\n"));
    h.undo();
    assert_eq!(p.text("a"), None);
    h.redo();
    h.redo();
    assert_eq!(p.text("a").as_deref(), Some("second\n"));
    h.undo();
    h.say("three");
    assert_eq!(p.text("a").as_deref(), Some("third\n"));
    h.undo();
    assert_eq!(p.text("a").as_deref(), Some("first\n"));
    h.undo();
    assert_eq!(p.text("a"), None);
}

#[test]
fn a_file_that_changed_after_the_question_is_asked_about_again() {
    let p = Project::new();
    p.put("a", "old\n");
    let (mut h, _) = p.start(&[reply(&[p.write("a", "new\n")]), says("ok")]);
    h.say("go");
    let UndoPreview { turn, token, .. } = h.preview();
    p.put("a", "new\nmine\n");
    let apply = Command::UndoApply { turn, token };
    let refused = h.client.blocking(apply).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Stale);
    assert_eq!(p.text("a").as_deref(), Some("new\nmine\n"));
    assert_eq!(h.client.history().len(), 4);
    assert_eq!(stays(&h.preview()), [("a", "you changed it too")]);
}

#[test]
fn an_edit_after_an_undo_isnt_lost_by_redo() {
    let p = Project::new();
    p.put("a", "old\n");
    p.put("b", "old\n");
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "new\n"), p.write("b", "new\n")]),
        says("ok"),
    ]);
    h.say("go");
    h.undo();
    p.put("a", "old\nmine\n");
    h.redo();
    assert_eq!(p.text("a").as_deref(), Some("old\nmine\n"));
    assert_eq!(p.text("b").as_deref(), Some("new\n"));
    let events = h.until(|event| matches!(event, Event::TurnsRedone { .. }));
    let Some(Event::TurnsRedone { did, .. }) = events.last() else {
        panic!()
    };
    assert_eq!((did.back, did.stays.len()), (1, 1));
}

#[test]
fn a_stopped_turn_can_be_taken_back() {
    let p = Project::new();
    p.put("a", "old\n");
    let gate = Gate::new();
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "new\n")]),
        json!({"events": [{"text": "And now"}, {"wait_for_file": gate.path()}]}),
    ]);
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(h.undo().0, "go");
    assert_eq!(p.text("a").as_deref(), Some("old\n"));
}

/// capy dies after `cut` of the records of an undo, with `done` of the files put back
#[test]
fn a_crash_in_the_middle_of_an_undo() {
    for done in 0..=2 {
        let p = Project::new();
        p.put("a", "old a\n");
        p.put("b", "old b\n");
        let (mut h, model) = p.start(&[
            reply(&[p.write("a", "new a\n"), p.write("b", "new b\n")]),
            says("ok"),
        ]);
        h.say("go");
        let id = p.id();
        h.undo();
        h.close();
        let file = p.store.home().journal_file(id);
        let whole = fs::read_to_string(&file).unwrap();
        let started = whole.find("undo_started").unwrap();
        let started = started + whole[started..].find('\n').unwrap() + 1;
        fs::write(&file, &whole[..started]).unwrap();
        if done < 2 {
            p.put("b", "new b\n");
        }
        if done < 1 {
            p.put("a", "new a\n");
        }
        // One that hadn't got to its place, and one that nobody knows
        p.put(&format!("{TEMP}1"), "old b\n");
        p.put(&format!("{TEMP}2"), "whose?\n");

        let mut h = p.reopen(model, id);
        let warnings = h.client.snapshot_now().warnings.clone();
        let warned = format!("{done} of 2 files were done");
        assert!(warnings.iter().any(|w| w.contains(&warned)), "{warnings:?}");
        assert!(p.text(&format!("{TEMP}1")).is_none());
        assert!(p.text(&format!("{TEMP}2")).is_some());
        // The conversation still has the turn, and the rest can be done
        assert_eq!(h.client.history().len(), 5);
        assert_eq!(h.undo().0, "go");
        assert_eq!(p.text("a").as_deref(), Some("old a\n"));
        assert_eq!(p.text("b").as_deref(), Some("old b\n"));
        h.redo();
        assert_eq!(p.text("a").as_deref(), Some("new a\n"));
        assert_eq!(p.text("b").as_deref(), Some("new b\n"));
        h.close();
        // It is told once
        let h = p.reopen(model, id);
        assert!(h.client.snapshot_now().warnings.is_empty());
    }
}

#[test]
fn a_step_without_an_end_stays() {
    let p = Project::new();
    p.put("a", "old\n");
    let (mut h, model) = p.start(&[reply(&[p.write("a", "new\n")]), says("ok")]);
    h.say("go");
    let id = p.id();
    h.close();
    let file = p.store.home().journal_file(id);
    let whole = fs::read_to_string(&file).unwrap();
    let ended = |line: &&str| !(line.contains("file_step") && line.contains("\"done\":true"));
    let cut: String = whole.split_inclusive('\n').filter(ended).collect();
    assert_ne!(cut, whole);
    fs::write(&file, cut).unwrap();
    let mut h = p.reopen(model, id);
    let preview = h.preview();
    assert_eq!(
        stays(&preview),
        [("a", "capy stopped while it was changed")]
    );
    h.undo();
    assert_eq!(p.text("a").as_deref(), Some("new\n"));
}

#[test]
fn files_of_an_older_capy_and_of_a_lost_record_stay() {
    let p = Project::new();
    p.put("a", "old\n");
    p.put("b", "old\n");
    let (mut h, model) = p.start(&[
        reply(&[p.write("a", "new\n")]),
        says("ok"),
        reply(&[p.write("b", "new\n")]),
        says("ok"),
    ]);
    h.say("one");
    h.say("two");
    let id = p.id();
    h.close();
    fs::remove_dir_all(p.store.home().undo_dir(id).join("files")).unwrap();
    let mut h = p.reopen(model, id);
    assert_eq!(stays(&h.preview()), [("b", "its record is gone")]);
    h.undo();
    h.close();
    let file = p.store.home().journal_file(id);
    let whole = fs::read_to_string(&file).unwrap();
    let old = whole.split_inclusive('\n');
    let old: String = old.filter(|line| !line.contains("file_step")).collect();
    fs::write(&file, old).unwrap();
    let mut h = p.reopen(model, id);
    let preview = h.preview();
    assert!(files(&preview).is_empty());
    assert_eq!(
        stays(&preview)[0].1,
        "capy has no copy of it",
        "{preview:?}"
    );
    h.undo();
    assert_eq!(p.text("a").as_deref(), Some("new\n"));
    assert_eq!(p.text("b").as_deref(), Some("new\n"));
}

#[test]
fn a_thread_that_isnt_saved_leaves_the_files_and_no_trace() {
    let p = Project::new();
    p.put("a", "old\n");
    let model =
        leak(scripted::model(&script(&[reply(&[p.write("a", "new\n")]), says("ok")])).unwrap());
    let mut config = p.config(model);
    config.store = None;
    let mut h = Harness::new(config);
    h.say("go");
    let preview = h.preview();
    assert!(files(&preview).is_empty());
    assert_eq!(preview.stays.len(), 1);
    assert_eq!(preview.stays[0].why, "this thread isn't saved");
    h.undo();
    assert_eq!(p.text("a").as_deref(), Some("new\n"));
    assert!(!p.dir.path().join("capy").exists());
}

#[test]
fn the_record_is_there_before_the_file_changes() {
    let p = Project::new();
    p.put("a", "old\n");
    let (mut h, _) = p.start(&[reply(&[p.write("a", "new\n")]), says("ok")]);
    h.say("go");
    let id = p.id();
    h.close();
    let resume = open(&p.store, id).unwrap();
    let bodies = resume.opened.records.iter().map(|record| &record.body);
    let steps: Vec<_> = bodies
        .filter_map(|body| match body {
            RecordBody::FileStep(step) => Some(step),
            _ => None,
        })
        .collect();
    assert_eq!(steps.len(), 2);
    assert!(!steps[0].done && steps[1].done);
    assert_eq!(steps[0].files[0].path.0, p.path("a"));
    let contents = p.store.home().undo_dir(id).join("files");
    let id = steps[0].files[0].before.as_ref().unwrap().id().unwrap();
    assert!(contents.join(id).is_file());
}
