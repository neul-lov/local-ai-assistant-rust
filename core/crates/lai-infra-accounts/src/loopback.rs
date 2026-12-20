//! The loopback redirect receiver: `http://127.0.0.1:<random port>/oauth2callback`, one link each.
//!
//! Only `127.0.0.1` is bound (never all interfaces). The first request to the callback path ends
//! the wait; other paths (a browser asking for `/favicon.ico`) get 404. The page shown to the user
//! says nothing but whether linking can go on, and the socket is closed right after.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::accounts::{
    LoopbackCallback, LoopbackListener, LoopbackResult, MAX_BAD_CALLBACK_REQUESTS,
};
use lai_contracts::errors::{LaiError, LaiResult};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const CALLBACK_PATH: &str = "/oauth2callback";
const MAX_REQUEST: usize = 16 * 1024;
/// Reading one connection's request never blocks the listener for longer than this.
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// What one accepted loopback connection ended with.
enum ConnectionOutcome {
    /// A callback with the link's own state: the wait ends.
    Final(LoopbackResult),
    /// A callback with a foreign state (or none): ignored by the waiter.
    BadState,
}

pub struct TcpLoopbackListener;

#[async_trait]
impl LoopbackListener for TcpLoopbackListener {
    async fn bind(&self) -> LaiResult<Arc<dyn LoopbackCallback>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| {
            LaiError::internal("could not open the loopback port").detail("error", e.to_string())
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| LaiError::internal("no loopback port").detail("error", e.to_string()))?
            .port();
        Ok(Arc::new(TcpCallback {
            port,
            listener: tokio::sync::Mutex::new(Some(listener)),
        }))
    }
}

pub struct TcpCallback {
    port: u16,
    listener: tokio::sync::Mutex<Option<TcpListener>>,
}

const OK_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Local AI Assistant</title>\
<p>The account is connected to Local AI Assistant. You can close this tab.</p>";
const DENIED_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Local AI Assistant</title>\
<p>Linking was cancelled. You can close this tab.</p>";

/// Parse `GET <target> HTTP/1.1`; the query of the callback path, if it is one.
pub fn parse_request_line(head: &str) -> Option<Option<LoopbackResult>> {
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    if parts.next()? != "GET" {
        return Some(None);
    }
    let target = parts.next()?;
    let url = url::Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    if url.path() != CALLBACK_PATH {
        return Some(None);
    }
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            _ => {}
        }
    }
    Some(Some(match (code, error) {
        (_, Some(error)) => LoopbackResult::Denied {
            error: error.chars().take(100).collect(),
            state,
        },
        (Some(code), None) => LoopbackResult::Code {
            code,
            state: state.unwrap_or_default(),
        },
        (None, None) => LoopbackResult::Denied {
            error: "missing_code".into(),
            state,
        },
    }))
}

#[async_trait]
impl LoopbackCallback for TcpCallback {
    fn port(&self) -> u16 {
        self.port
    }

    async fn wait(&self, timeout_seconds: f64, expected_state: &str) -> LaiResult<LoopbackResult> {
        // Held for the whole wait: a second concurrent wait is refused, and a timeout leaves the
        // listener in place so the app can wait again.
        let Ok(mut guard) = self.listener.try_lock() else {
            return Err(LaiError::conflict("this link is already being completed"));
        };
        let Some(listener) = guard.as_ref() else {
            return Err(LaiError::conflict("this link was already completed"));
        };
        let expected = expected_state.to_string();
        let wait = async {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<ConnectionOutcome>(8);
            // Each connection is read in its own task, so a client that sends nothing (or slowly)
            // never holds up the browser's redirect. Dropping the set on timeout aborts them.
            let mut tasks = tokio::task::JoinSet::new();
            let mut bad = 0usize;
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut stream, peer) = accepted.map_err(|e| {
                            LaiError::internal("loopback accept failed").detail("error", e.to_string())
                        })?;
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        let tx = tx.clone();
                        let expected = expected.clone();
                        tasks.spawn(async move {
                            if let Some(outcome) = handle_connection(&mut stream, &expected).await {
                                let _ = tx.send(outcome).await;
                            }
                        });
                    }
                    msg = rx.recv() => {
                        match msg {
                            Some(ConnectionOutcome::Final(result)) => return Ok(result),
                            Some(ConnectionOutcome::BadState) => {
                                bad += 1;
                                if bad > MAX_BAD_CALLBACK_REQUESTS {
                                    return Err(LaiError::security_policy(
                                        "too many loopback requests carried another link's state",
                                    )
                                    .detail("reason", "state_mismatch"));
                                }
                            }
                            None => {}
                        }
                    }
                }
                while tasks.try_join_next().is_some() {}
            }
        };
        match tokio::time::timeout(Duration::from_secs_f64(timeout_seconds.max(0.0)), wait).await {
            Ok(result) => {
                *guard = None;
                result
            }
            Err(_) => Err(LaiError::timeout(
                "the browser did not come back to the app in time",
            )),
        }
    }
}

async fn write_response(stream: &mut TcpStream, response: &str) {
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Read one connection's request (at most [`CONNECTION_READ_TIMEOUT`]) and answer it. A callback
/// carrying this link's state is returned; one with another state gets a 400 and is ignored by the
/// waiter; anything else (another path, a bad request) gets a 404.
async fn handle_connection(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Option<ConnectionOutcome> {
    let mut buf = vec![0u8; MAX_REQUEST];
    let mut used = 0;
    let head = loop {
        let read = tokio::time::timeout(
            CONNECTION_READ_TIMEOUT,
            stream.read(&mut buf[used..]),
        )
        .await;
        match read {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break None,
            Ok(Ok(n)) => {
                used += n;
                let text = String::from_utf8_lossy(&buf[..used]).to_string();
                if text.contains("\r\n\r\n") || used >= MAX_REQUEST {
                    break Some(text);
                }
            }
        }
    };
    let Some(head) = head else { return None };
    match parse_request_line(&head) {
        Some(Some(result)) => {
            let state_matches = match &result {
                LoopbackResult::Code { state, .. } => state == expected_state,
                LoopbackResult::Denied { state, .. } => {
                    state.as_deref() == Some(expected_state)
                }
            };
            if !state_matches {
                write_response(
                    stream,
                    "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
                return Some(ConnectionOutcome::BadState);
            }
            let page = if matches!(result, LoopbackResult::Code { .. }) {
                OK_PAGE
            } else {
                DENIED_PAGE
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Cache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{page}",
                page.len()
            );
            write_response(stream, &response).await;
            Some(ConnectionOutcome::Final(result))
        }
        _ => {
            write_response(
                stream,
                "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_lines() {
        assert_eq!(
            parse_request_line("GET /oauth2callback?code=4%2F0Ab&state=xyz HTTP/1.1\r\n"),
            Some(Some(LoopbackResult::Code {
                code: "4/0Ab".into(),
                state: "xyz".into()
            }))
        );
        assert_eq!(
            parse_request_line("GET /oauth2callback?error=access_denied&state=s HTTP/1.1\r\n"),
            Some(Some(LoopbackResult::Denied {
                error: "access_denied".into(),
                state: Some("s".into())
            }))
        );
        assert_eq!(
            parse_request_line("GET /favicon.ico HTTP/1.1\r\n"),
            Some(None)
        );
        assert_eq!(
            parse_request_line("POST /oauth2callback HTTP/1.1\r\n"),
            Some(None)
        );
    }
}
