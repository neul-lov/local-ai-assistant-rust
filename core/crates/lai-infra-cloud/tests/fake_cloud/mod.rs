//! A chat-completions server on 127.0.0.1 for tests: it answers from a script and keeps what it
//! was sent. No test talks to a real provider or needs a key.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// One scripted answer.
#[derive(Clone, Debug)]
pub enum Answer {
    /// Stream these pieces, then finish.
    Text(Vec<String>),
    /// Stream these pieces, then close the connection without an end.
    Broken(Vec<String>),
    /// Stream these pieces, then an error inside the stream.
    StreamError(Vec<String>, u16),
    /// Tool calls: (name, argument pieces).
    Call(String, Vec<String>),
    Status(u16, Option<u64>, String),
    /// Accept the request and say nothing.
    Silent,
}

impl Answer {
    pub fn text(text: &str) -> Self {
        // Two pieces, so streaming is really exercised.
        let middle = text.chars().count() / 2;
        Answer::Text(vec![
            text.chars().take(middle).collect(),
            text.chars().skip(middle).collect(),
        ])
    }

    pub fn status(status: u16) -> Self {
        Answer::Status(status, None, "{}".into())
    }
}

#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub authorization: Option<String>,
    pub body: Value,
}

impl Seen {
    /// Everything the request carried, for "this text never left" checks.
    pub fn text(&self) -> String {
        self.body.to_string()
    }
}

#[derive(Default)]
struct State {
    script: VecDeque<Answer>,
    /// Used when the script is empty.
    otherwise: Option<Answer>,
    seen: Vec<Seen>,
}

pub struct FakeCloud {
    pub base_url: String,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for FakeCloud {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"id": "x", "object": "chat.completion.chunk",
               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    )
}

impl FakeCloud {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, state).await;
                });
            }
        });
        Self {
            base_url,
            state,
            task,
        }
    }

    pub fn push(&self, answer: Answer) -> &Self {
        self.state.lock().unwrap().script.push_back(answer);
        self
    }

    /// Answer every request that has no scripted answer like this.
    pub fn otherwise(&self, answer: Answer) -> &Self {
        self.state.lock().unwrap().otherwise = Some(answer);
        self
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }

    pub fn count(&self) -> usize {
        self.state.lock().unwrap().seen.len()
    }

    pub fn all_text(&self) -> String {
        self.seen().iter().map(Seen::text).collect()
    }
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Seen>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            return Ok(None);
        }
        bytes.extend_from_slice(&buffer[..n]);
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (key, value) = l.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    let length: usize = header("content-length")
        .and_then(|l| l.parse().ok())
        .unwrap_or(0);
    while bytes.len() < head_end + length {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..n]);
    }
    Ok(Some(Seen {
        path: head.split_whitespace().nth(1).unwrap_or("").to_string(),
        authorization: header("authorization"),
        body: serde_json::from_slice(&bytes[head_end..]).unwrap_or(Value::Null),
    }))
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) -> std::io::Result<()> {
    let Some(seen) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let answer = {
        let mut state = state.lock().unwrap();
        state.seen.push(seen);
        let next = state.script.pop_front();
        next.or_else(|| state.otherwise.clone())
            .unwrap_or_else(|| Answer::status(500))
    };
    const OK: &str =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let end = |finish: &str| {
        format!(
            "{}data: {}\n\ndata: [DONE]\n\n",
            chunk(json!({}), Some(finish)),
            json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 7}})
        )
    };
    match answer {
        Answer::Silent => {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        Answer::Status(status, retry_after, body) => {
            let retry = retry_after.map_or(String::new(), |s| format!("retry-after: {s}\r\n"));
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\n{retry}content-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
        }
        Answer::Text(parts) | Answer::Broken(parts) | Answer::StreamError(parts, _)
            if parts.is_empty() =>
        {
            stream.write_all(OK.as_bytes()).await?;
        }
        Answer::Text(parts) => {
            stream.write_all(OK.as_bytes()).await?;
            for part in parts {
                stream
                    .write_all(chunk(json!({"content": part}), None).as_bytes())
                    .await?;
                stream.flush().await?;
                tokio::task::yield_now().await;
            }
            stream.write_all(end("stop").as_bytes()).await?;
        }
        Answer::Broken(parts) => {
            stream.write_all(OK.as_bytes()).await?;
            for part in parts {
                stream
                    .write_all(chunk(json!({"content": part}), None).as_bytes())
                    .await?;
            }
        }
        Answer::StreamError(parts, code) => {
            stream.write_all(OK.as_bytes()).await?;
            for part in parts {
                stream
                    .write_all(chunk(json!({"content": part}), None).as_bytes())
                    .await?;
            }
            stream
                .write_all(format!("data: {}\n\n", json!({"error": {"code": code}})).as_bytes())
                .await?;
        }
        Answer::Call(name, parts) => {
            stream.write_all(OK.as_bytes()).await?;
            for (n, part) in parts.into_iter().enumerate() {
                let function = if n == 0 {
                    json!({"name": name, "arguments": part})
                } else {
                    json!({"arguments": part})
                };
                let call =
                    json!({"tool_calls": [{"index": 0, "id": "call_1", "function": function}]});
                stream.write_all(chunk(call, None).as_bytes()).await?;
            }
            stream.write_all(end("tool_calls").as_bytes()).await?;
        }
    }
    stream.shutdown().await
}
