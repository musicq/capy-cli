//! What a server refuses, and what the session does about it: the real Claude adapter against a local HTTP server

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::*;
use crate::llm::Registry;

/// A server that answers each request with the next reply, and keeps what it was sent
struct Server {
    registry: &'static Registry,
    requests: Arc<Mutex<Vec<Value>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    fn new(replies: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for (status, reply) in replies {
                let (socket, _) = listener.accept().unwrap();
                let mut socket = BufReader::new(socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    socket.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                        length = n.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                let head = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let socket = socket.get_mut();
                socket.write_all(head.as_bytes()).unwrap();
                socket.write_all(reply.as_bytes()).unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = format!("[providers.anthropic]\napi_key = 'mock'\nbase_url = 'http://{addr}'");
        std::fs::write(&path, config).unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none());
        Self {
            registry: Box::leak(Box::new(registry)),
            requests,
            _dir: dir,
        }
    }

    fn harness(&self) -> Harness {
        let mut config = Config::new(
            self.registry,
            SessionPrompt::capture().unwrap(),
            SkillCatalog::default(),
        );
        config.model = self.registry.find("anthropic/claude-haiku-5-5").unwrap();
        Harness::new(config)
    }

    /// The messages of a request, as text
    fn messages(&self, request: usize) -> String {
        self.requests.lock().unwrap()[request]["messages"].to_string()
    }
}

/// A Claude reply with signed thinking
fn reply(text: &str) -> (u16, String) {
    let block =
        |index, delta| json!({"type": "content_block_delta", "index": index, "delta": delta});
    let events = [
        json!({"type": "content_block_start", "index": 0,
               "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        block(
            0,
            json!({"type": "thinking_delta", "thinking": format!("about {text}")}),
        ),
        block(0, json!({"type": "signature_delta", "signature": "sig"})),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        block(1, json!({"type": "text_delta", "text": text})),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
    ];
    (200, events.map(|e| format!("data: {e}\n\n")).concat())
}

fn refusal(message: &str) -> (u16, String) {
    let error =
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}});
    (400, error.to_string())
}

const BOUND: &str = "messages.1.content.0: `thinking` block is bound to a different conversation";

#[test]
fn a_request_refused_for_old_thinking_is_sent_again_without_it() {
    let server = Server::new(vec![
        reply("one"),
        refusal(BOUND),
        reply("two"),
        reply("three"),
    ]);
    let mut h = server.harness();
    for text in ["first", "second", "third"] {
        h.send(text).unwrap();
        assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    }
    assert!(server.messages(1).contains("about one"));
    assert!(!server.messages(2).contains("about one"));
    assert!(server.messages(2).contains("\"one\""));
    // The old thinking stays away, and the new one is sent back as always
    assert!(!server.messages(3).contains("about one"));
    assert!(server.messages(3).contains("about two"));
}

#[test]
fn a_second_refusal_ends_the_turn() {
    let server = Server::new(vec![reply("one"), refusal(BOUND), refusal(BOUND)]);
    let mut h = server.harness();
    h.send("first").unwrap();
    h.turn();
    h.send("second").unwrap();
    let (outcome, error) = ended(&h.turn());
    assert_eq!(outcome, Outcome::Failed);
    assert!(error.unwrap().contains("bound to a different conversation"));
}

#[test]
fn an_answer_that_never_begins_is_asked_for_again() {
    let busy =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
    let server = Server::new(vec![
        // The connection closes before anything came
        (200, String::new()),
        (529, busy.to_string()),
        // The same in a stream that began well
        (200, format!("data: {busy}\n\n")),
        reply("one"),
    ]);
    let mut h = server.harness();
    h.send("first").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let reasons = events.iter().filter_map(|event| match event {
        Event::Retry { retry } => Some(retry.as_ref()?.reason.clone()),
        _ => None,
    });
    assert_eq!(
        reasons.collect::<Vec<_>>(),
        [
            "The connection to Claude was lost",
            "Claude is overloaded",
            "Claude is overloaded"
        ]
    );
    let requests = server.requests.lock().unwrap();
    assert!(requests.iter().all(|request| *request == requests[0]));
}
