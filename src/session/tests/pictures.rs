//! Pictures that `read_file` opens: in the conversation, in the journal, and for a model that can't see

use super::*;
use crate::attachment::tests::png_bytes;

fn read(id: &str, path: &Path) -> serde_json::Value {
    json!({"tool_call": {"id": id, "name": "read_file", "arguments": {"path": path}}})
}

/// The results in the history: the text, whether it is an error, and the pictures
fn results(h: &Harness) -> Vec<(String, bool, Vec<llm::Image>)> {
    let result = |message: &Message| match message {
        Message::ToolResult(result) => Some((
            result.content.clone(),
            result.is_error,
            result.images.clone(),
        )),
        _ => None,
    };
    h.client.history().iter().filter_map(result).collect()
}

#[test]
fn a_picture_stays_in_the_thread_and_a_model_that_cannot_see_goes_on_without_it() {
    let (_dir, store) = temp_store();
    let folder = tempfile::tempdir().unwrap();
    let shot = folder.path().join("shot.png");
    std::fs::write(&shot, png_bytes(3, 2)).unwrap();
    let says = format!("{}: PNG, 3×2", shot.display());
    let script = [
        json!({"events": [read("r1", &shot)]}),
        json!({"expect": {"tool_results": ["r1"], "tool_result_contains": says}, "events": [{"text": "White."}]}),
    ];
    let script = script.map(|line| line.to_string()).join("\n");
    let mut h = Harness::new(in_store(leak(scripted::model(&script).unwrap()), &store));
    h.send("look").unwrap();
    let envelopes = h.turn_envelopes();
    let id = thread_of(&envelopes);
    let row = envelopes.iter().find_map(|envelope| match &envelope.event {
        Event::ToolResult { summary, .. } => summary.clone(),
        _ => None,
    });
    assert_eq!(row.as_deref(), Some("3×2"));
    let before = results(&h);
    let (text, is_error, pictures) = &before[0];
    assert_eq!((text, *is_error, pictures.len()), (&says, false, 1));
    assert_eq!(pictures[0].mime, "image/png");
    h.close();

    // Unlike a picture in the user's message, this one doesn't stop the user: the adapters send a note in its place
    let script = [
        json!({"events": [read("r2", &shot)]}),
        json!({"expect": {"tool_result_contains": "scripted can't see pictures."}, "events": [{"text": "Pity."}]}),
    ];
    let script = script.map(|line| line.to_string()).join("\n");
    let mut blind = scripted::model(&script).unwrap();
    blind.vision = false;
    let mut h = reopen(leak(blind), &store, id);
    assert_eq!(results(&h), before);
    h.send("and now?").unwrap();
    h.until(|event| matches!(event, Event::TurnEnded { turn: 2, .. }));
    let after = results(&h);
    let (_, is_error, pictures) = &after[1];
    assert!(*is_error && pictures.is_empty());
}
