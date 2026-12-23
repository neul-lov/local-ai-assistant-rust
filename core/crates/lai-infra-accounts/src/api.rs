//! Gmail and Calendar REST calls (minimal scopes: `gmail.readonly`, `gmail.send`,
//! `calendar.events[.readonly]`). Everything returned is data from mail senders and calendar
//! invitations: the core marks it untrusted.

use async_trait::async_trait;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{TimeZone, Utc};
use lai_contracts::components::accounts::{
    CalendarEvent, GoogleApi, MailMessage, MailMessageSummary, NewCalendarEvent, OutgoingMail,
    Secret,
};
use lai_contracts::config::AccountsConfig;
use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::{json, Value};

use crate::http::{client, error_from, network_error};

/// Longest body returned by `gmail_read` (characters).
pub const MAX_BODY_CHARS: usize = 20_000;

pub struct GoogleRest {
    gmail: String,
    calendar: String,
    http: reqwest::Client,
}

fn valid_id(id: &str) -> LaiResult<&str> {
    if !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Ok(id)
    } else {
        Err(LaiError::validation("not a valid message id"))
    }
}

fn header(headers: &Value, name: &str) -> String {
    headers
        .as_array()
        .and_then(|list| {
            list.iter().find(|h| {
                h.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
        })
        .and_then(|h| h.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(500)
        .collect()
}

fn received_at(message: &Value) -> Option<String> {
    let ms: i64 = message.get("internalDate")?.as_str()?.parse().ok()?;
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn decode_part(data: &str) -> Option<String> {
    let bytes = URL_SAFE
        .decode(data)
        .or_else(|_| URL_SAFE_NO_PAD.decode(data))
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Very small HTML to text: drop tags, scripts and styles, decode a few entities.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let lower = html.to_ascii_lowercase();
    let mut i = 0;
    let bytes = html.as_bytes();
    // Blocks to skip, and whether an end tag may still follow. A failed search is not repeated: a
    // mail of thousands of unclosed `<script>` tags would take time in the square of its size.
    let mut blocks = [("<script", "</script>", true), ("<style", "</style>", true)];
    while i < bytes.len() {
        if bytes[i] == b'<' {
            for (open, close, may_close) in &mut blocks {
                if *may_close && lower[i..].starts_with(*open) {
                    match lower[i..].find(*close) {
                        Some(end) => i += end,
                        None => *may_close = false,
                    }
                }
            }
            let tag_end = html[i..].find('>').map_or(bytes.len(), |e| i + e + 1);
            let tag = &lower[i..tag_end.min(lower.len())];
            let name = tag.trim_start_matches(['<', '/']);
            if ["br", "p", "div", "li", "tr", "h1", "h2", "h3"]
                .iter()
                .any(|b| {
                    name.starts_with(b)
                        && !name[b.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
                })
            {
                out.push('\n');
            }
            i = tag_end;
        } else {
            let next = html[i..].find('<').map_or(bytes.len(), |n| i + n);
            out.push_str(&html[i..next]);
            i = next;
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// The plain-text body of a `format=full` message: the first `text/plain` part, else the first
/// `text/html` part as text.
pub fn message_body(payload: &Value) -> String {
    fn find(part: &Value, mime: &str) -> Option<String> {
        if part.get("mimeType").and_then(Value::as_str) == Some(mime) {
            if let Some(data) = part.pointer("/body/data").and_then(Value::as_str) {
                return decode_part(data);
            }
        }
        part.get("parts")?
            .as_array()?
            .iter()
            .find_map(|p| find(p, mime))
    }
    let text = find(payload, "text/plain")
        .or_else(|| find(payload, "text/html").map(|h| html_to_text(&h)))
        .unwrap_or_default();
    text.chars().take(MAX_BODY_CHARS).collect()
}

/// No header injection: one line, bounded.
fn header_value(field: &str, value: &str) -> LaiResult<String> {
    if value.contains('\r') || value.contains('\n') {
        return Err(LaiError::validation(format!(
            "{field} must be a single line"
        )));
    }
    Ok(value.to_string())
}

/// RFC 2822 message, base64url (Gmail `raw`). The subject is RFC 2047 encoded, the body base64.
pub fn raw_message(from: &str, mail: &OutgoingMail) -> LaiResult<String> {
    if mail.to.is_empty() {
        return Err(LaiError::validation("at least one recipient is needed"));
    }
    let mut to = Vec::new();
    for address in &mail.to {
        let address = header_value("to", address)?;
        if !address.contains('@') || address.contains(',') {
            return Err(LaiError::validation("not an email address"));
        }
        to.push(address);
    }
    let subject = header_value("subject", &mail.subject)?;
    let body = STANDARD.encode(mail.body.as_bytes());
    let wrapped: Vec<&str> = body
        .as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    let message = format!(
        "From: {}\r\nTo: {}\r\nSubject: =?UTF-8?B?{}?=\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
        header_value("from", from)?,
        to.join(", "),
        STANDARD.encode(subject.as_bytes()),
        wrapped.join("\r\n"),
    );
    Ok(URL_SAFE.encode(message.as_bytes()))
}

fn event_time(value: &Value) -> String {
    value
        .get("dateTime")
        .or_else(|| value.get("date"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn parse_event(item: &Value) -> CalendarEvent {
    let text = |key: &str, n: usize| {
        item.get(key)
            .and_then(Value::as_str)
            .map(|s| s.chars().take(n).collect::<String>())
    };
    CalendarEvent {
        id: text("id", 256).unwrap_or_default(),
        title: text("summary", 500).unwrap_or_default(),
        start: item.get("start").map(event_time).unwrap_or_default(),
        end: item.get("end").map(event_time).unwrap_or_default(),
        location: text("location", 500),
        description: text("description", 2000),
    }
}

impl GoogleRest {
    pub fn new(config: &AccountsConfig) -> LaiResult<Self> {
        Ok(Self {
            gmail: config.gmail_api_base.trim_end_matches('/').to_string(),
            calendar: config.calendar_api_base.trim_end_matches('/').to_string(),
            http: client()?,
        })
    }

    async fn get(
        &self,
        what: &str,
        url: &str,
        token: &Secret,
        query: &[(&str, String)],
    ) -> LaiResult<Value> {
        let response = self
            .http
            .get(url)
            .bearer_auth(token.expose())
            .query(query)
            .send()
            .await
            .map_err(|e| network_error(what, &e))?;
        if !response.status().is_success() {
            return Err(error_from(what, response).await);
        }
        response
            .json()
            .await
            .map_err(|_| LaiError::internal(format!("{what}: unexpected answer")))
    }

    async fn post(&self, what: &str, url: &str, token: &Secret, body: Value) -> LaiResult<Value> {
        let response = self
            .http
            .post(url)
            .bearer_auth(token.expose())
            .json(&body)
            .send()
            .await
            .map_err(|e| network_error(what, &e))?;
        if !response.status().is_success() {
            return Err(error_from(what, response).await);
        }
        response
            .json()
            .await
            .map_err(|_| LaiError::internal(format!("{what}: unexpected answer")))
    }
}

#[async_trait]
impl GoogleApi for GoogleRest {
    async fn gmail_search(
        &self,
        token: &Secret,
        query: &str,
        limit: i64,
    ) -> LaiResult<Vec<MailMessageSummary>> {
        let list = self
            .get(
                "the Gmail search",
                &format!("{}/gmail/v1/users/me/messages", self.gmail),
                token,
                &[
                    ("q", query.to_string()),
                    ("maxResults", limit.clamp(1, 20).to_string()),
                ],
            )
            .await?;
        let ids: Vec<String> = list
            .get("messages")
            .and_then(Value::as_array)
            .map(|m| {
                m.iter()
                    .filter_map(|x| x.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut out = Vec::new();
        for id in ids.iter().take(limit.clamp(1, 20) as usize) {
            let id = valid_id(id)?;
            let message = self
                .get(
                    "reading a Gmail message",
                    &format!("{}/gmail/v1/users/me/messages/{id}", self.gmail),
                    token,
                    &[
                        ("format", "metadata".into()),
                        ("metadataHeaders", "From".into()),
                        ("metadataHeaders", "Subject".into()),
                    ],
                )
                .await?;
            let headers = message
                .pointer("/payload/headers")
                .cloned()
                .unwrap_or(Value::Null);
            out.push(MailMessageSummary {
                id: id.to_string(),
                thread_id: message
                    .get("threadId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sender: header(&headers, "From"),
                subject: header(&headers, "Subject"),
                snippet: message
                    .get("snippet")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(500)
                    .collect(),
                received_at: received_at(&message),
            });
        }
        Ok(out)
    }

    async fn gmail_read(&self, token: &Secret, message_id: &str) -> LaiResult<MailMessage> {
        let id = valid_id(message_id)?;
        let message = self
            .get(
                "reading a Gmail message",
                &format!("{}/gmail/v1/users/me/messages/{id}", self.gmail),
                token,
                &[("format", "full".into())],
            )
            .await?;
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        let headers = payload.get("headers").cloned().unwrap_or(Value::Null);
        Ok(MailMessage {
            id: id.to_string(),
            thread_id: message
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            sender: header(&headers, "From"),
            to: header(&headers, "To"),
            subject: header(&headers, "Subject"),
            received_at: received_at(&message),
            body: message_body(&payload),
        })
    }

    async fn gmail_send(
        &self,
        token: &Secret,
        from: &str,
        mail: &OutgoingMail,
    ) -> LaiResult<String> {
        let raw = raw_message(from, mail)?;
        let sent = self
            .post(
                "sending the mail",
                &format!("{}/gmail/v1/users/me/messages/send", self.gmail),
                token,
                json!({"raw": raw}),
            )
            .await?;
        Ok(sent
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    async fn calendar_events(
        &self,
        token: &Secret,
        time_min: &str,
        time_max: &str,
        limit: i64,
    ) -> LaiResult<Vec<CalendarEvent>> {
        let list = self
            .get(
                "reading the calendar",
                &format!("{}/calendar/v3/calendars/primary/events", self.calendar),
                token,
                &[
                    ("timeMin", time_min.to_string()),
                    ("timeMax", time_max.to_string()),
                    ("singleEvents", "true".into()),
                    ("orderBy", "startTime".into()),
                    ("maxResults", limit.clamp(1, 50).to_string()),
                ],
            )
            .await?;
        Ok(list
            .get("items")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(parse_event).collect())
            .unwrap_or_default())
    }

    async fn calendar_create(
        &self,
        token: &Secret,
        event: &NewCalendarEvent,
    ) -> LaiResult<CalendarEvent> {
        let mut body = json!({
            "summary": event.title,
            "start": {"dateTime": event.start},
            "end": {"dateTime": event.end},
        });
        if let Some(location) = &event.location {
            body["location"] = json!(location);
        }
        if let Some(description) = &event.description {
            body["description"] = json!(description);
        }
        let created = self
            .post(
                "creating the event",
                &format!("{}/calendar/v3/calendars/primary/events", self.calendar),
                token,
                body,
            )
            .await?;
        Ok(parse_event(&created))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclosed_blocks_do_not_make_a_mail_slow() {
        let started = std::time::Instant::now();
        let text = html_to_text(&format!("<p>안녕</p>{}", "<script><style>".repeat(40_000)));
        assert!(text.contains("안녕"));
        // It took minutes when every tag searched the rest of the mail for an end tag.
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(
            html_to_text("<style>a{}</style>x<script>b()</script>y<SCRIPT>c</SCRIPT>z"),
            "xyz"
        );
        assert_eq!(html_to_text("a<script>b"), "ab");
    }

    #[test]
    fn raw_message_is_rfc2822_and_refuses_header_injection() {
        let mail = OutgoingMail {
            to: vec!["a@example.com".into()],
            subject: "회의 일정".into(),
            body: "안녕하세요".into(),
        };
        let raw = raw_message("me@example.com", &mail).unwrap();
        let text = String::from_utf8(URL_SAFE.decode(raw).unwrap()).unwrap();
        assert!(
            text.starts_with("From: me@example.com\r\nTo: a@example.com\r\nSubject: =?UTF-8?B?")
        );
        assert!(text.contains("Content-Transfer-Encoding: base64"));
        let bad = OutgoingMail {
            to: vec!["a@example.com\r\nBcc: evil@example.com".into()],
            ..mail.clone()
        };
        assert!(raw_message("me@example.com", &bad).is_err());
        let bad = OutgoingMail {
            subject: "x\nBcc: evil@example.com".into(),
            ..mail.clone()
        };
        assert!(raw_message("me@example.com", &bad).is_err());
        let none = OutgoingMail { to: vec![], ..mail };
        assert!(raw_message("me@example.com", &none).is_err());
    }

    #[test]
    fn bodies_prefer_plain_text() {
        let payload = json!({"mimeType": "multipart/alternative", "parts": [
            {"mimeType": "text/html", "body": {"data": URL_SAFE.encode("<p>Hi <b>there</b></p>")}},
            {"mimeType": "text/plain", "body": {"data": URL_SAFE.encode("Hi there")}},
        ]});
        assert_eq!(message_body(&payload), "Hi there");
        let html_only = json!({"mimeType": "text/html", "body": {"data": URL_SAFE.encode("<style>x{}</style><div>Line</div>a &amp; b")}});
        assert_eq!(message_body(&html_only).trim(), "Line\na & b".trim());
    }

    #[test]
    fn ids_are_checked() {
        assert!(valid_id("18c2f0a9b1d3e4f5").is_ok());
        assert!(valid_id("../../etc").is_err());
        assert!(valid_id("").is_err());
    }
}
