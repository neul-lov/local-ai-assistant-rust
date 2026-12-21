//! The DevTools protocol over a pipe: JSON messages, each terminated by a NUL byte.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lai_contracts::base::JsonMap;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, watch};

use crate::py::{read_record, trunc, Record};

/// Largest message read from Chromium (64 MiB).
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// Default time to wait for an answer.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// A worker-side failure with a `BrowserOpError` reason code.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerError {
    pub code: String,
    pub message: String,
    pub details: JsonMap,
}

impl WorkerError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: JsonMap::new(),
        }
    }

    pub fn detail(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.to_string(), value.into());
        self
    }
}

/// Why an operation failed (Python: `WorkerError`, `TimeoutError`, any other exception).
#[derive(Clone, Debug, PartialEq)]
pub enum OpError {
    Worker(WorkerError),
    Timeout,
    Other(String),
}

impl From<WorkerError> for OpError {
    fn from(err: WorkerError) -> Self {
        OpError::Worker(err)
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::Worker(e) => f.write_str(&e.message),
            OpError::Timeout => f.write_str("timed out"),
            OpError::Other(m) => f.write_str(m),
        }
    }
}

pub type OpResult<T> = Result<T, OpError>;

fn not_running() -> OpError {
    WorkerError::new("BROWSER_ERROR", "the browser is not running").into()
}

/// An event handler: `(params, sessionId)`. Handlers run in the read loop and must not block;
/// asynchronous work is spawned by the handler itself.
pub type Handler = Arc<dyn Fn(Value, Option<String>) + Send + Sync>;

type Writer = Box<dyn AsyncWrite + Unpin + Send>;
type Pending = oneshot::Sender<Result<JsonMap, WorkerError>>;

pub struct Cdp {
    writer: tokio::sync::Mutex<Option<Writer>>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Pending>>,
    handlers: Mutex<HashMap<String, Vec<Handler>>>,
    closed: watch::Sender<bool>,
}

impl Cdp {
    pub fn new(writer: impl AsyncWrite + Unpin + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            writer: tokio::sync::Mutex::new(Some(Box::new(writer))),
            next: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            handlers: Mutex::new(HashMap::new()),
            closed: watch::channel(false).0,
        })
    }

    pub fn on(&self, method: &str, handler: Handler) {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(method.to_string())
            .or_default()
            .push(handler);
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub async fn wait_closed(&self) {
        let mut rx = self.closed.subscribe();
        let _ = rx.wait_for(|closed| *closed).await;
    }

    /// Closes our end of the pipe to Chromium (it then exits).
    pub async fn close_writer(&self) {
        if let Some(mut writer) = self.writer.lock().await.take() {
            let _ = writer.shutdown().await;
        }
    }

    /// Sends a command and waits for its answer. `params` should be an object (or null).
    pub async fn send(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> OpResult<JsonMap> {
        if self.is_closed() {
            return Err(not_running());
        }
        let msg_id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let params = if params.is_null() { json!({}) } else { params };
        let mut message = json!({"id": msg_id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = Value::String(session.to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(msg_id, tx);
        let mut data = serde_json::to_vec(&message).map_err(|e| OpError::Other(e.to_string()))?;
        data.push(0);
        let written = {
            let mut guard = self.writer.lock().await;
            match guard.as_mut() {
                Some(writer) => match writer.write_all(&data).await {
                    Ok(()) => writer.flush().await,
                    Err(e) => Err(e),
                },
                None => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            }
        };
        if written.is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&msg_id);
            return Err(not_running());
        }
        let reply = tokio::time::timeout(timeout, rx).await;
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&msg_id);
        let reply = match reply {
            Err(_) => return Err(OpError::Timeout),
            Ok(Err(_)) => {
                return Err(WorkerError::new("BROWSER_ERROR", "the browser exited").into())
            }
            Ok(Ok(Err(e))) => return Err(e.into()),
            Ok(Ok(Ok(reply))) => reply,
        };
        if let Some(error) = reply.get("error") {
            let text = match error.get("message") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => crate::py::py_str(other),
                None => "protocol error".to_string(),
            };
            return Err(WorkerError::new("CDP_ERROR", trunc(&text, 500))
                .detail("method", method)
                .into());
        }
        Ok(match reply.get("result") {
            Some(Value::Object(map)) => map.clone(),
            _ => JsonMap::new(),
        })
    }

    /// Reads answers and events until the pipe closes (or a message is too large).
    pub async fn read_loop(&self, reader: impl AsyncRead + Unpin) {
        let mut reader = BufReader::with_capacity(64 * 1024, reader);
        loop {
            let raw = match read_record(&mut reader, 0, MAX_MESSAGE).await {
                Ok(Record::Data(raw)) => raw,
                Ok(Record::Eof { .. }) | Ok(Record::TooLong) | Err(_) => break,
            };
            let Ok(Value::Object(message)) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            if let Some(id) = message.get("id") {
                let id = id.as_u64();
                let sender = id.and_then(|id| {
                    self.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                });
                if let Some(sender) = sender {
                    let _ = sender.send(Ok(message));
                }
                continue;
            }
            let method = crate::py::py_str_opt(message.get("method"));
            let handlers = self
                .handlers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&method)
                .cloned();
            if let Some(handlers) = handlers {
                let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                let session = message
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                for handler in handlers {
                    handler(params.clone(), session.clone());
                }
            }
        }
        self.closed.send_replace(true);
        let pending: Vec<Pending> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for sender in pending {
            let _ = sender.send(Err(WorkerError::new("BROWSER_ERROR", "the browser exited")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    /// A fake Chromium on the other end of an in-memory pipe.
    async fn peer_read(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut buf = Vec::new();
        reader.read_until(0, &mut buf).await.unwrap();
        assert_eq!(buf.pop(), Some(0), "every message ends with NUL");
        serde_json::from_slice(&buf).unwrap()
    }

    #[tokio::test]
    async fn framing_answers_events_and_errors() {
        let (to_chrome, chrome_in) = tokio::io::duplex(1 << 20);
        let (mut chrome_out, from_chrome) = tokio::io::duplex(1 << 20);
        let cdp = Cdp::new(to_chrome);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        cdp.on(
            "Page.frameNavigated",
            Arc::new(move |params, session| {
                seen2
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((params, session))
            }),
        );
        let loop_cdp = cdp.clone();
        let reader_task = tokio::spawn(async move { loop_cdp.read_loop(from_chrome).await });
        let mut chrome_in = BufReader::new(chrome_in);

        let call = {
            let cdp = cdp.clone();
            tokio::spawn(async move {
                cdp.send(
                    "Browser.getVersion",
                    Value::Null,
                    Some("S1"),
                    DEFAULT_TIMEOUT,
                )
                .await
            })
        };
        let msg = peer_read(&mut chrome_in).await;
        assert_eq!(msg["method"], "Browser.getVersion");
        assert_eq!(msg["params"], json!({}));
        assert_eq!(msg["sessionId"], "S1");
        // an event, then the answer split across two writes
        chrome_out
            .write_all(b"{\"method\":\"Page.frameNavigated\",\"params\":{\"frame\":{\"id\":\"F\"}},\"sessionId\":\"S1\"}\0")
            .await
            .unwrap();
        let answer = format!(
            "{{\"id\":{},\"result\":{{\"product\":\"X/1\"}}}}\0",
            msg["id"]
        );
        let (a, b) = answer.as_bytes().split_at(5);
        chrome_out.write_all(a).await.unwrap();
        chrome_out.write_all(b).await.unwrap();
        let result = call.await.unwrap().unwrap();
        assert_eq!(result["product"], "X/1");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner())[0]
                .1
                .as_deref(),
            Some("S1")
        );

        // a protocol error becomes CDP_ERROR, cut to 500 characters
        let call = {
            let cdp = cdp.clone();
            tokio::spawn(async move {
                cdp.send("Bad.method", json!({"a": 1}), None, DEFAULT_TIMEOUT)
                    .await
            })
        };
        let msg = peer_read(&mut chrome_in).await;
        assert!(msg.get("sessionId").is_none());
        let long = "x".repeat(600);
        let answer = json!({"id": msg["id"], "error": {"code": -32601, "message": long}});
        chrome_out
            .write_all(format!("{answer}\0").as_bytes())
            .await
            .unwrap();
        match call.await.unwrap() {
            Err(OpError::Worker(e)) => {
                assert_eq!(e.code, "CDP_ERROR");
                assert_eq!(e.message.len(), 500);
                assert_eq!(e.details["method"], "Bad.method");
            }
            other => panic!("unexpected {other:?}"),
        }

        // no answer in time
        let r = cdp
            .send("Slow", Value::Null, None, Duration::from_millis(50))
            .await;
        assert_eq!(r, Err(OpError::Timeout));
        let _ = peer_read(&mut chrome_in).await;

        // Chromium goes away: waiting calls fail, later calls say it is not running
        let call = {
            let cdp = cdp.clone();
            tokio::spawn(async move { cdp.send("Never", Value::Null, None, DEFAULT_TIMEOUT).await })
        };
        let _ = peer_read(&mut chrome_in).await;
        drop(chrome_out);
        reader_task.await.unwrap();
        match call.await.unwrap() {
            Err(OpError::Worker(e)) => assert_eq!(e.message, "the browser exited"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(cdp.is_closed());
        match cdp.send("After", Value::Null, None, DEFAULT_TIMEOUT).await {
            Err(OpError::Worker(e)) => assert_eq!(e.message, "the browser is not running"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn closing_the_writer_ends_the_peer_stream() {
        let (to_chrome, mut chrome_in) = tokio::io::duplex(1024);
        let cdp = Cdp::new(to_chrome);
        cdp.close_writer().await;
        let mut rest = Vec::new();
        chrome_in.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
        match cdp.send("X", Value::Null, None, DEFAULT_TIMEOUT).await {
            Err(OpError::Worker(e)) => assert_eq!(e.message, "the browser is not running"),
            other => panic!("unexpected {other:?}"),
        }
    }
}
