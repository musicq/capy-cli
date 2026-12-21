//! A tiny MCP server for capy's tests: newline-delimited JSON-RPC on stdin/stdout, written by hand so the
//! tests exercise the real protocol messages rather than a shared library on both sides.
//! `cargo test` builds it; the tests in src/mcp.rs spawn it from target/<profile>/examples.
//!
//! Tools: echo (text back), fail (isError), picture (an image), env (reports variables), slow (sleeps)

use std::io::{BufRead, Write};

use serde_json::{Value, json};

fn main() {
    // Servers log to stderr; capy must keep that off its screen
    eprintln!("fake server starting");
    if std::env::var_os("FAKE_MCP_EXIT").is_some() {
        eprintln!("fake: told to exit");
        std::process::exit(3);
    }
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            // A notification (initialized, cancelled): nothing to answer
            continue;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str);
        // Answer slow calls from a thread so the server keeps reading (and sees the cancellation)
        if method == Some("tools/call") && params["name"] == "slow" {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                send(
                    json!({"result": {"content": [{"type": "text", "text": "finally"}]}}),
                    id,
                );
            });
            continue;
        }
        let reply = match method {
            Some("initialize") => json!({"result": {
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "0.0.0"},
            }}),
            Some("ping") => json!({"result": {}}),
            Some("tools/list") => json!({"result": {"tools": tools()}}),
            Some("tools/call") => json!({"result": call(&params)}),
            _ => json!({"error": {"code": -32601, "message": "method not found"}}),
        };
        if !send(reply, id) {
            break;
        }
    }
}

fn send(mut reply: Value, id: Value) -> bool {
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = id;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{reply}").and_then(|_| out.flush()).is_ok()
}

fn tools() -> Value {
    let text =
        json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]});
    json!([
        {"name": "echo", "description": "Echo the text back", "inputSchema": text},
        {"name": "fail", "description": "Always fails", "inputSchema": {"type": "object"}},
        {"name": "picture", "description": "Returns a tiny image", "inputSchema": {"type": "object"}},
        {"name": "env", "description": "Reports environment variables",
         "inputSchema": {"type": "object", "properties": {"names": {"type": "array", "items": {"type": "string"}}}}},
        {"name": "slow", "description": "Sleeps for ten seconds", "inputSchema": {}},
        {"name": "dotted.name", "inputSchema": {"type": "object"}},
    ])
}

fn call(params: &Value) -> Value {
    let args = &params["arguments"];
    let text = |s: String| json!({"content": [{"type": "text", "text": s}]});
    match params["name"].as_str().unwrap_or("") {
        "echo" => text(format!("echo: {}", args["text"].as_str().unwrap_or(""))),
        "fail" => json!({"content": [{"type": "text", "text": "it broke"}], "isError": true}),
        "picture" => json!({"content": [
            {"type": "text", "text": "a picture"},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
        ]}),
        "env" => {
            let names = args["names"].as_array().cloned().unwrap_or_default();
            let lines: Vec<String> = names
                .iter()
                .filter_map(Value::as_str)
                .map(|name| match std::env::var(name) {
                    Ok(value) => format!("{name}={value}"),
                    Err(_) => format!("{name} unset"),
                })
                .collect();
            text(lines.join("\n"))
        }
        other => {
            json!({"content": [{"type": "text", "text": format!("unknown tool {other}")}], "isError": true})
        }
    }
}
