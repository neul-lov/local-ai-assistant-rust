//! The shared HTTP client and error mapping (no response body ever reaches an error or a log).

use std::time::Duration;

use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::Value;

/// Error `details.reason` for an expired or revoked access token (HTTP 401).
pub const REASON_UNAUTHORIZED: &str = "unauthorized";
/// Error `details.reason` for a refused refresh token or code (`invalid_grant`).
pub const REASON_INVALID_GRANT: &str = "invalid_grant";

pub fn client() -> LaiResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("LocalAIAssistant")
        .build()
        .map_err(|e| {
            LaiError::internal("could not create the HTTP client").detail("error", e.to_string())
        })
}

fn short(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

pub fn network_error(what: &str, err: &reqwest::Error) -> LaiError {
    // reqwest errors may contain the URL (with query); keep only the kind.
    let kind = if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else {
        "request"
    };
    LaiError::internal(format!("{what}: network error ({kind})")).detail("network", kind)
}

/// Turn a non-success response into an error: Google's `error` / `error_description` or
/// `error.message`, the status, and a reason for 401 and `invalid_grant`.
pub async fn error_from(what: &str, response: reqwest::Response) -> LaiError {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let (code, description) = match &body {
        Value::Object(map) => match map.get("error") {
            Some(Value::String(code)) => (
                code.clone(),
                map.get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            Some(Value::Object(err)) => (
                err.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_string(),
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            _ => ("error".to_string(), String::new()),
        },
        _ => ("error".to_string(), String::new()),
    };
    let message = if description.is_empty() {
        format!("{what} failed (HTTP {status}, {})", short(&code, 64))
    } else {
        format!(
            "{what} failed (HTTP {status}, {}): {}",
            short(&code, 64),
            short(&description, 300)
        )
    };
    let err = match status {
        401 => LaiError::permission_denied(message).detail("reason", REASON_UNAUTHORIZED),
        403 => LaiError::permission_denied(message),
        404 => LaiError::not_found(message),
        429 | 500..=599 => LaiError::resource_exhausted(message),
        _ if code == REASON_INVALID_GRANT => {
            LaiError::permission_denied(message).detail("reason", REASON_INVALID_GRANT)
        }
        _ => LaiError::validation(message),
    };
    err.detail("status", status)
        .detail("google_error", short(&code, 64))
}

pub fn has_reason(err: &LaiError, reason: &str) -> bool {
    err.details
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|r| r == reason)
}
