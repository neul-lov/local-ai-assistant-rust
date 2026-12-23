//! The OpenAI-compatible JSON: requests out, stream chunks in, HTTP answers to failures.

use std::net::IpAddr;

use serde_json::{json, Value};
use url::Url;

use lai_contracts::components::model_runtime::{ChatMessage, SamplingOverrides};
use lai_contracts::components::routing::CloudFailure;

/// Name of the function a model is made to call when it cannot answer in a JSON schema directly.
pub const ANSWER_FUNCTION: &str = "answer";
/// Reasoning models spend part of `max_tokens` before the first word of the answer.
const REASONING_HEADROOM: i64 = 512;

/// A function the model may call.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON schema of the arguments.
    pub parameters: Value,
}

/// A call the model asks for. `arguments` is the model's text: JSON, but not checked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// How a request asks for its options. A provider or model that refuses one way gets the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Everything: `response_format` for a schema, low reasoning effort.
    Full,
    /// Without the provider-specific options.
    Basic,
    /// A schema as the parameters of one function that must be called.
    Function,
    /// Messages only.
    Bare,
}

impl Style {
    pub fn next(self, has_schema: bool) -> Option<Self> {
        match (self, has_schema) {
            (Style::Full, _) => Some(Style::Basic),
            (Style::Basic, true) => Some(Style::Function),
            (Style::Basic, false) | (Style::Function, _) => Some(Style::Bare),
            (Style::Bare, _) => None,
        }
    }
}

/// Plain `http` is fine only for a server on this Mac.
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    }
}

/// A usable base URL: `https` (or `http` on this Mac), without a user name, query or fragment.
pub fn base_url(text: &str) -> Option<Url> {
    let url = Url::parse(text.trim()).ok()?;
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url));
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    (scheme_ok && plain && url.host().is_some()).then_some(url)
}

pub fn chat_url(base: &Url) -> String {
    format!("{}/chat/completions", base.as_str().trim_end_matches('/'))
}

fn schema_value(schema: &str) -> Value {
    serde_json::from_str(schema).unwrap_or_else(|_| json!({"type": "object"}))
}

fn functions(tools: &[ToolDefinition]) -> Value {
    tools
        .iter()
        .map(|t| {
            json!({"type": "function", "function": {
                "name": t.name, "description": t.description, "parameters": t.parameters,
            }})
        })
        .collect()
}

pub fn request_body(
    provider: &str,
    model: &str,
    messages: &[ChatMessage],
    overrides: &SamplingOverrides,
    json_schema: Option<&str>,
    tools: &[ToolDefinition],
    style: Style,
) -> Value {
    let mut messages: Vec<Value> = messages
        .iter()
        .map(|m| json!({"role": m.role.as_str(), "content": m.content}))
        .collect();
    if let (Style::Bare, Some(schema)) = (style, json_schema) {
        messages.push(json!({"role": "system", "content": format!(
            "Reply with one JSON object that matches this JSON schema, and nothing else:\n{schema}"
        )}));
    }
    let mut body = json!({"model": model, "messages": messages, "stream": true});
    let mut set = |key: &str, value: Value| {
        body[key] = value;
    };
    if let Some(n) = overrides.max_tokens {
        set("max_tokens", json!(n + REASONING_HEADROOM));
    }
    if let Some(t) = overrides.temperature {
        set("temperature", json!(t));
    }
    if let Some(p) = overrides.top_p {
        set("top_p", json!(p));
    }
    if style == Style::Full {
        set("stream_options", json!({"include_usage": true}));
        match provider {
            "groq" | "gemini" => set("reasoning_effort", json!("low")),
            "openrouter" => set("reasoning", json!({"effort": "low", "exclude": true})),
            _ => {}
        }
    }
    if !tools.is_empty() {
        set("tools", functions(tools));
        set("tool_choice", json!("auto"));
    } else if let Some(schema) = json_schema {
        match style {
            Style::Full | Style::Basic => set(
                "response_format",
                json!({"type": "json_schema", "json_schema": {
                    "name": ANSWER_FUNCTION, "schema": schema_value(schema), "strict": false,
                }}),
            ),
            Style::Function => {
                set(
                    "tools",
                    functions(&[ToolDefinition {
                        name: ANSWER_FUNCTION.into(),
                        description: "Give the answer.".into(),
                        parameters: schema_value(schema),
                    }]),
                );
                set(
                    "tool_choice",
                    json!({"type": "function", "function": {"name": ANSWER_FUNCTION}}),
                );
            }
            Style::Bare => {}
        }
    }
    body
}

/// What a non-success HTTP answer means. `body` is looked at for the error code only.
pub fn failure(status: u16, body: &Value) -> CloudFailure {
    // `{"error": {...}}`, or Gemini's `[{"error": {...}}]`.
    let error = body
        .get("error")
        .or_else(|| body.get(0).and_then(|b| b.get("error")));
    let code = error
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match status {
        _ if code == "context_length_exceeded" => CloudFailure::TooLarge,
        413 => CloudFailure::TooLarge,
        // 402: a free account's credits are used up.
        429 | 402 => CloudFailure::RateLimited,
        408 | 504 => CloudFailure::Timeout,
        401 | 403 => CloudFailure::Auth,
        500..=599 => CloudFailure::Server,
        _ if is_bad_key(error) => CloudFailure::Auth,
        _ => CloudFailure::Rejected,
    }
}

/// Gemini answers a wrong key with 400 and this reason.
fn is_bad_key(error: Option<&Value>) -> bool {
    error
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
        .is_some_and(|details| {
            details
                .iter()
                .any(|d| d.get("reason").and_then(Value::as_str) == Some("API_KEY_INVALID"))
        })
}

/// One `chat.completion.chunk`, reduced to what is used.
#[derive(Debug, Default, PartialEq)]
pub struct Delta {
    pub text: String,
    /// Pieces of tool calls: (index in the answer, the piece).
    pub calls: Vec<(usize, ToolCall)>,
    pub finish_reason: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
}

/// `Err` for something that is no chunk, or an error sent inside the stream.
pub fn parse_chunk(data: &str) -> Result<Delta, CloudFailure> {
    let value: Value = serde_json::from_str(data).map_err(|_| CloudFailure::BadResponse)?;
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        let status = error
            .get("code")
            .and_then(|c| c.as_u64().or_else(|| c.as_str()?.parse().ok()))
            .and_then(|c| u16::try_from(c).ok())
            .filter(|c| *c >= 400);
        return Err(match status {
            Some(status) => failure(status, &value),
            None => CloudFailure::BadResponse,
        });
    }
    let mut delta = Delta::default();
    if let Some(usage) = value.get("usage") {
        delta.prompt_tokens = usage.get("prompt_tokens").and_then(Value::as_i64);
        delta.completion_tokens = usage.get("completion_tokens").and_then(Value::as_i64);
    }
    let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
        return Ok(delta); // the usage chunk has no choices
    };
    delta.finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(d) = choice.get("delta") {
        // `reasoning` and `reasoning_content` are the model's notes, not the answer.
        delta.text = d
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for (n, call) in d
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map_or(n, |i| i as usize);
            let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
            let function = call.get("function");
            delta.calls.push((
                index,
                ToolCall {
                    id: text(call.get("id")),
                    name: text(function.and_then(|f| f.get("name"))),
                    arguments: text(function.and_then(|f| f.get("arguments"))),
                },
            ));
        }
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_addresses_are_accepted() {
        for ok in [
            "https://api.groq.com/openai/v1",
            "http://127.0.0.1:1234/v1",
            "http://localhost:11434/v1/",
            "http://[::1]:1/v1",
        ] {
            assert!(base_url(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://example.com/v1",
            "http://127.0.0.1.example.com/v1",
            "https://user:pw@example.com/v1",
            "https://example.com/v1?key=1",
            "ftp://example.com",
            "file:///etc/passwd",
            "example.com",
            "",
        ] {
            assert!(base_url(bad).is_none(), "{bad}");
        }
        assert_eq!(
            chat_url(&base_url("https://a.b/v1/").unwrap()),
            "https://a.b/v1/chat/completions"
        );
    }

    #[test]
    fn a_schema_is_asked_for_in_three_ways() {
        let schema = r#"{"type":"object"}"#;
        let body = |style| {
            request_body(
                "groq",
                "m",
                &[ChatMessage::user("hi")],
                &SamplingOverrides::default(),
                Some(schema),
                &[],
                style,
            )
        };
        assert_eq!(body(Style::Full)["response_format"]["type"], "json_schema");
        assert_eq!(body(Style::Full)["reasoning_effort"], "low");
        assert!(body(Style::Basic).get("reasoning_effort").is_none());
        let function = body(Style::Function);
        assert!(function.get("response_format").is_none());
        assert_eq!(function["tools"][0]["function"]["name"], ANSWER_FUNCTION);
        let bare = body(Style::Bare);
        assert!(bare.get("tools").is_none());
        assert!(bare["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains(schema));
        let mut style = Style::Full;
        let mut n = 1;
        while let Some(next) = style.next(true) {
            style = next;
            n += 1;
        }
        assert_eq!((style, n), (Style::Bare, 4));
    }

    #[test]
    fn http_answers_become_failures() {
        let none = Value::Null;
        for (status, expected) in [
            (429, CloudFailure::RateLimited),
            (402, CloudFailure::RateLimited),
            (413, CloudFailure::TooLarge),
            (401, CloudFailure::Auth),
            (503, CloudFailure::Server),
            (504, CloudFailure::Timeout),
            (404, CloudFailure::Rejected),
            (302, CloudFailure::Rejected),
        ] {
            assert_eq!(failure(status, &none), expected, "{status}");
        }
        let long = json!({"error": {"code": "context_length_exceeded"}});
        assert_eq!(failure(400, &long), CloudFailure::TooLarge);
        let gemini = json!([{"error": {"code": 400, "details": [{"reason": "API_KEY_INVALID"}]}}]);
        assert_eq!(failure(400, &gemini), CloudFailure::Auth);
    }

    #[test]
    fn chunks_are_reduced_to_text_and_calls() {
        let d = parse_chunk(
            r#"{"choices":[{"delta":{"content":"a","reasoning":"hidden"},"finish_reason":null}]}"#,
        )
        .unwrap();
        assert_eq!((d.text.as_str(), d.finish_reason), ("a", None));
        let d = parse_chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c","function":{"name":"f","arguments":"{"}}]}}]}"#).unwrap();
        assert_eq!(d.calls[0].0, 1);
        assert_eq!(d.calls[0].1.name, "f");
        assert_eq!(
            parse_chunk(r#"{"error":{"code":429,"message":"slow down"}}"#),
            Err(CloudFailure::RateLimited)
        );
        assert_eq!(parse_chunk("<html>"), Err(CloudFailure::BadResponse));
    }
}
