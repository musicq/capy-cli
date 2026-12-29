//! Shared client for DeepSeek's standalone Search and Fetch APIs.
//! The agent awaits this directly, so Esc drops the request, body read or retry sleep.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::{sleep, timeout};

use crate::llm::{WebApi, status_text};

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("web HTTP client")
});

const TIMEOUT: Duration = Duration::from_secs(45);

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub async fn post<T: DeserializeOwned>(api: &WebApi, tool: &str, body: Value) -> Result<T> {
    timeout(TIMEOUT, async {
        let mut attempt = 0;
        loop {
            let response = api
                .request(&CLIENT, tool)
                .json(&body)
                .send()
                .await
                .map_err(|_| anyhow!("could not send DeepSeek {tool} request"))?;
            let status = response.status();
            if status == StatusCode::OK {
                return response
                    .json()
                    .await
                    .map_err(|_| anyhow!("invalid DeepSeek {tool} response"));
            }
            // Never include raw proxy errors or response bodies, which can echo credentials.
            if attempt == 2 || !retry(status) {
                let named = status_text(status);
                bail!("DeepSeek {tool} returned {named}: {}", reason(status));
            }
            drop(response);
            sleep(Duration::from_millis(250 << attempt)).await;
            attempt += 1;
        }
    })
    .await
    .map_err(|_| anyhow!("DeepSeek {tool} timed out after {}s", TIMEOUT.as_secs()))?
}

fn retry(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429) || status.is_server_error()
}

fn reason(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "invalid request",
        401 => "invalid DeepSeek API key",
        402 => "insufficient DeepSeek balance",
        403 => "rejected by security policy",
        404 => "no usable content",
        408 => "request body timed out",
        413 => "request too large",
        429 => "rate limit exceeded",
        504 => "gateway timed out",
        _ if status.is_server_error() => "server error",
        _ => "unexpected status",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{REGISTRY, Registry};
    use crate::tools::{web_fetch, web_search};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    // A real HTTP boundary, with a fake inline key and proxy path. Verify the
    // request before returning each response. No changes to HOME or the environment.
    fn mock_api(listener: &TcpListener) -> WebApi {
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[providers.deepseek]\napi_key='mock-secret'\nbase_url='http://{addr}/proxy/v1/'"
            ),
        )
        .unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none());
        registry.web.unwrap()
    }

    async fn mock(
        tool: &'static str,
        replies: Vec<(u16, Value)>,
    ) -> (WebApi, JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = mock_api(&listener);
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (code, reply) in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut header = String::new();
                while !header.ends_with("\r\n\r\n") {
                    assert_ne!(socket.read_line(&mut header).await.unwrap(), 0);
                }
                assert!(header.starts_with(&format!("POST /proxy/v1/tools/{tool} HTTP/1.1\r\n")));
                let header = header.to_lowercase();
                assert!(header.contains("authorization: bearer mock-secret\r\n"));
                assert!(header.contains("content-type: application/json\r\n"));
                let len = header
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap();
                let mut body = vec![0; len.parse().unwrap()];
                socket.read_exact(&mut body).await.unwrap();
                requests.push(serde_json::from_slice(&body).unwrap());
                let reply = reply.to_string();
                let response = format!(
                    "HTTP/1.1 {code} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (api, task)
    }

    #[tokio::test]
    async fn search_bodies_and_optional_fields() {
        let hits = json!({"results":[
            {"title":"One", "url":"https://one", "date":"2026-06-01T00:00:00Z",
             "site_name":"Site", "summary":"Useful\n\ntext", "snippet":"unused", "content":""},
            {"title":"Two", "url":"https://two", "date":null, "site_name":null,
             "site_icon":null, "summary":"", "snippet":"Fallback"}
        ]});
        let empty = json!({"results":[]});
        let (api, server) = mock(
            "search",
            vec![(200, hits), (200, empty.clone()), (200, empty)],
        )
        .await;
        for query in ["".into(), "x".repeat(10_001)] {
            assert!(
                web_search::run(&api, &json!({"query": query}))
                    .await
                    .is_err()
            );
        }
        let content = web_search::run(&api, &json!({"query":"a"})).await.unwrap();
        assert_eq!(
            content,
            "1. One\nhttps://one · 2026-06-01T00:00:00Z · Site\nUseful text\n\n2. Two\nhttps://two\nFallback"
        );
        assert_eq!(web_search::summarize(&content), "2 results");
        for count in [-1, 55] {
            let empty = web_search::run(&api, &json!({"query":"b","count":count}))
                .await
                .unwrap();
            assert_eq!(empty, web_search::EMPTY);
            assert_eq!(web_search::summarize(&empty), "no results");
        }
        assert_eq!(
            server.await.unwrap(),
            [
                json!({"query":"a","count":8}),
                json!({"query":"b","count":1}),
                json!({"query":"b","count":20})
            ]
        );
    }

    #[tokio::test]
    async fn fetch_retries_and_keeps_offset_local() {
        let (api, server) = mock(
            "fetch",
            vec![
                (429, Value::Null),
                (500, Value::Null),
                (200, json!({"title":"A\npage","content":"一**abc**"})),
            ],
        )
        .await;
        let url = "https://example.org/";
        let page = web_fetch::run(&api, &json!({"url":url,"offset":1}))
            .await
            .unwrap();
        assert_eq!(page, "# A page\n\n**abc**");
        assert_eq!(web_fetch::summarize(&page), "A page · 7 chars");
        assert_eq!(server.await.unwrap(), vec![json!({"url":url}); 3]);
    }

    #[tokio::test]
    async fn errors_do_not_echo_the_key() {
        let (api, server) = mock(
            "search",
            vec![
                (401, json!({"error":"mock-secret"})),
                (200, json!({"results":"mock-secret"})),
            ],
        )
        .await;
        for expected in [
            "invalid DeepSeek API key",
            "invalid DeepSeek search response",
        ] {
            let err = web_search::run(&api, &json!({"query":"a"}))
                .await
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(expected));
            assert!(!text.contains("mock-secret"));
        }
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cancelling_a_turn_drops_the_pending_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = mock_api(&listener);
        let task =
            tokio::spawn(async move { web_search::run(&api, &json!({"query": "cancel"})).await });
        timeout(Duration::from_secs(5), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            // The server never replies. The UI aborts the whole turn on Esc.
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            while socket.read(&mut buf).await.unwrap() != 0 {}
        })
        .await
        .expect("request still running after cancellation");
    }

    #[test]
    fn retry_only_transient_errors() {
        for (code, transient, hint) in [
            (400, false, "invalid"),
            (401, false, "key"),
            (402, false, "balance"),
            (403, false, "policy"),
            (404, false, "content"),
            (408, true, "timed out"),
            (413, false, "large"),
            (429, true, "rate"),
            (500, true, "server"),
            (503, true, "server"),
            (504, true, "gateway"),
        ] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(retry(status), transient);
            assert!(reason(status).contains(hint));
        }
    }

    #[tokio::test]
    #[ignore = "uses DEEPSEEK_API_KEY and incurs Search and Fetch charges"]
    async fn live_web_tools() {
        // In tests REGISTRY loads built-ins only, so only DEEPSEEK_API_KEY can enable this.
        let api = REGISTRY.web.as_ref().expect("set DEEPSEEK_API_KEY");
        let search = web_search::run(
            api,
            &json!({"query":"site:rust-lang.org Rust programming language","count":2}),
        )
        .await
        .unwrap();
        assert!(search.starts_with("1. ") && search.contains("https://"));
        let page = web_fetch::run(api, &json!({"url":"https://doc.rust-lang.org/book/"}))
            .await
            .unwrap();
        assert!(page.starts_with("# ") && page.contains("Rust"));
        println!(
            "{} and {} characters of formatted Markdown",
            web_search::summarize(&search),
            page.chars().count()
        );
    }
}
