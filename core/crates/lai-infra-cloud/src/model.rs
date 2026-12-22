//! [`CloudLanguageModel`]: a chat model behind an OpenAI-compatible API.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use reqwest::header::{HeaderValue, AUTHORIZATION, RETRY_AFTER};
use serde_json::Value;
use uuid::Uuid;

use lai_contracts::components::llm::{
    approx_prompt_tokens, approx_tokens, CompleteOptions, Completion, LanguageModel,
};
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, FinishReason, GenerationChunk, SamplingOverrides,
};
use lai_contracts::components::routing::{
    CloudEndpoint, CloudEndpointSource, CloudFailure, CloudModel, RETRY_AFTER_DETAIL,
};
use lai_contracts::errors::{LaiError, LaiResult};

use crate::sse::{Event, Lines};
use crate::wire::{self, Delta, Style, ToolCall, ToolDefinition};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// More than any answer the app asks for.
const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;
const DEFAULT_RESERVE: i64 = 1024;

/// How long to wait for the next piece of an answer, read per request.
pub type TimeoutSource = Arc<dyn Fn() -> Duration + Send + Sync>;

/// A whole answer, with the tool calls the model asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

pub struct CloudLanguageModel {
    source: Arc<dyn CloudEndpointSource>,
    timeout: TimeoutSource,
    client: reqwest::Client,
    /// For a server on this Mac: never through a proxy.
    loopback: reqwest::Client,
    /// The way of asking that worked last, per (address, model, with schema).
    styles: Mutex<HashMap<(String, String, bool), Style>>,
}

fn client(proxy: bool) -> LaiResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        // A redirect would send the conversation to an address nobody chose.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("LocalAIAssistant");
    if !proxy {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| LaiError::internal("could not create the HTTP client"))
}

fn network_failure(err: &reqwest::Error) -> CloudFailure {
    if err.is_timeout() && !err.is_connect() {
        CloudFailure::Timeout
    } else if err.is_body() || err.is_decode() {
        CloudFailure::BadResponse
    } else {
        CloudFailure::Offline
    }
}

fn retry_after(response: &reqwest::Response) -> Option<i64> {
    let seconds: f64 = response
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds.ceil().min(86_400.0) as i64)
}

/// The stream of one accepted request.
struct Answer {
    response: reqwest::Response,
    lines: Lines,
    ready: std::collections::VecDeque<Event>,
    timeout: Duration,
    ended: bool,
}

impl Answer {
    async fn next(&mut self) -> Result<Option<Delta>, CloudFailure> {
        loop {
            match self.ready.pop_front() {
                Some(Event::Done) => return Ok(None),
                Some(Event::Data(data)) => return wire::parse_chunk(&data).map(Some),
                None if self.ended => return Ok(None),
                None => {}
            }
            let bytes = tokio::time::timeout(self.timeout, self.response.chunk())
                .await
                .map_err(|_| CloudFailure::Timeout)?
                .map_err(|e| network_failure(&e))?;
            match bytes {
                Some(bytes) => self.ready.extend(
                    self.lines
                        .push(&bytes)
                        .map_err(|_| CloudFailure::BadResponse)?,
                ),
                None => {
                    self.ended = true;
                    self.ready.extend(self.lines.finish());
                }
            }
        }
    }
}

/// Pieces of an answer as they arrive.
enum Piece {
    Text(String),
    Call(usize, ToolCall),
    End {
        finish_reason: String,
        prompt_tokens: Option<i64>,
        completion_tokens: Option<i64>,
    },
}

fn pieces(answer: Answer) -> BoxStream<'static, Result<Piece, CloudFailure>> {
    struct State {
        answer: Answer,
        queue: std::collections::VecDeque<Piece>,
        finish: Option<String>,
        usage: (Option<i64>, Option<i64>),
        bytes: usize,
        over: bool,
    }
    let state = State {
        answer,
        queue: Default::default(),
        finish: None,
        usage: (None, None),
        bytes: 0,
        over: false,
    };
    futures::stream::unfold(state, |mut s| async move {
        loop {
            if let Some(piece) = s.queue.pop_front() {
                return Some((Ok(piece), s));
            }
            if s.over {
                return None;
            }
            match s.answer.next().await {
                Err(failure) => {
                    s.over = true;
                    return Some((Err(failure), s));
                }
                Ok(Some(delta)) => {
                    s.usage.0 = delta.prompt_tokens.or(s.usage.0);
                    s.usage.1 = delta.completion_tokens.or(s.usage.1);
                    s.finish = delta.finish_reason.or(s.finish);
                    s.bytes += delta.text.len();
                    s.bytes += delta
                        .calls
                        .iter()
                        .map(|(_, c)| c.arguments.len())
                        .sum::<usize>();
                    if s.bytes > MAX_ANSWER_BYTES {
                        s.over = true;
                        return Some((Err(CloudFailure::BadResponse), s));
                    }
                    if !delta.text.is_empty() {
                        s.queue.push_back(Piece::Text(delta.text));
                    }
                    s.queue
                        .extend(delta.calls.into_iter().map(|(i, c)| Piece::Call(i, c)));
                }
                Ok(None) => {
                    s.over = true;
                    // Without a finish reason the answer broke off, however the stream ended.
                    return Some(match s.finish.take().filter(|f| f != "error") {
                        None => (Err(CloudFailure::BadResponse), s),
                        Some(finish_reason) => (
                            Ok(Piece::End {
                                finish_reason,
                                prompt_tokens: s.usage.0,
                                completion_tokens: s.usage.1,
                            }),
                            s,
                        ),
                    });
                }
            }
        }
    })
    .boxed()
}

impl CloudLanguageModel {
    pub fn new(source: Arc<dyn CloudEndpointSource>, timeout: TimeoutSource) -> LaiResult<Self> {
        Ok(Self {
            source,
            timeout,
            client: client(true)?,
            loopback: client(false)?,
            styles: Mutex::new(HashMap::new()),
        })
    }

    async fn endpoint(&self) -> LaiResult<CloudEndpoint> {
        self.source
            .endpoint()
            .await?
            .ok_or_else(|| CloudFailure::Auth.error(None))
    }

    fn styles(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String, bool), Style>> {
        self.styles.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Send the request; the way of asking steps down while the provider refuses it.
    async fn open(
        &self,
        messages: &[ChatMessage],
        overrides: &SamplingOverrides,
        json_schema: Option<&str>,
        tools: &[ToolDefinition],
    ) -> LaiResult<Answer> {
        let endpoint = self.endpoint().await?;
        let Some(base) = wire::base_url(&endpoint.base_url) else {
            return Err(LaiError::config(
                "the cloud provider's address must be https (or http on this Mac)",
            )
            .detail("cloud_failure", CloudFailure::Rejected.as_str()));
        };
        let has_schema = json_schema.is_some() && tools.is_empty();
        let known = (
            endpoint.base_url.clone(),
            endpoint.model.clone(),
            has_schema,
        );
        let mut style = self.styles().get(&known).copied().unwrap_or(Style::Full);
        loop {
            let body = wire::request_body(
                &endpoint.provider,
                &endpoint.model,
                messages,
                overrides,
                json_schema,
                tools,
                style,
            );
            match self.post(&base, &endpoint, &body).await {
                Ok(answer) => {
                    self.styles().insert(known, style);
                    return Ok(answer);
                }
                // Refused options are a 400 or 422; an unknown model (404) stays unknown.
                Err(err)
                    if CloudFailure::of(&err) == Some(CloudFailure::Rejected)
                        && matches!(
                            err.details.get("status").and_then(Value::as_u64),
                            Some(400 | 422)
                        ) =>
                {
                    let Some(next) = style.next(has_schema) else {
                        return Err(err);
                    };
                    log::info!("cloud.request_style from={style:?} to={next:?}");
                    style = next;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn post(
        &self,
        base: &url::Url,
        endpoint: &CloudEndpoint,
        body: &Value,
    ) -> LaiResult<Answer> {
        let client = if wire::is_loopback(base) {
            &self.loopback
        } else {
            &self.client
        };
        let mut request = client.post(wire::chat_url(base)).json(body);
        if let Some(key) = &endpoint.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
                .map_err(|_| CloudFailure::Auth.error(None))?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        let timeout = (self.timeout)();
        let response = tokio::time::timeout(timeout, request.send())
            .await
            .map_err(|_| CloudFailure::Timeout.error(None))?
            // The error itself is dropped: it can hold the address.
            .map_err(|e| network_failure(&e).error(None))?;
        let status = response.status();
        if status.is_success() {
            return Ok(Answer {
                response,
                lines: Lines::default(),
                ready: Default::default(),
                timeout,
                ended: false,
            });
        }
        let wait = retry_after(&response);
        let body = Self::error_body(response, timeout).await;
        let failure = wire::failure(status.as_u16(), &body);
        log::warn!(
            "cloud.request_failed provider={} status={} kind={failure}",
            endpoint.provider,
            status.as_u16()
        );
        let err = failure.error(Some(status.as_u16()));
        Err(match wait {
            Some(seconds) => err.detail(RETRY_AFTER_DETAIL, seconds),
            None => err,
        })
    }

    /// The error body, for its code only (it can quote the request).
    async fn error_body(mut response: reqwest::Response, timeout: Duration) -> Value {
        let read = async {
            let mut bytes = Vec::new();
            while let Ok(Some(chunk)) = response.chunk().await {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > MAX_ERROR_BYTES {
                    break;
                }
            }
            bytes
        };
        let bytes = tokio::time::timeout(timeout.min(Duration::from_secs(5)), read)
            .await
            .unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    /// A chat completion in which the model may call `tools`.
    pub async fn complete_with_tools(
        &self,
        messages: Vec<ChatMessage>,
        tools: &[ToolDefinition],
        options: &CompleteOptions,
    ) -> LaiResult<CloudReply> {
        let overrides = SamplingOverrides {
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            ..SamplingOverrides::default()
        };
        let answer = self
            .open(&messages, &overrides, options.json_schema.as_deref(), tools)
            .await?;
        let mut stream = pieces(answer);
        let mut text = String::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        while let Some(piece) = stream.next().await {
            match piece.map_err(|f| f.error(None))? {
                Piece::Text(t) => text.push_str(&t),
                Piece::Call(index, part) => {
                    if index >= 64 {
                        return Err(CloudFailure::BadResponse.error(None));
                    }
                    if calls.len() <= index {
                        calls.resize(index + 1, ToolCall::default());
                    }
                    let call = &mut calls[index];
                    if call.id.is_empty() {
                        call.id = part.id;
                    }
                    if call.name.is_empty() {
                        call.name = part.name;
                    }
                    call.arguments.push_str(&part.arguments);
                }
                Piece::End {
                    finish_reason,
                    prompt_tokens,
                    completion_tokens,
                } => {
                    calls.retain(|c| !c.name.is_empty());
                    if text.is_empty() && calls.is_empty() {
                        return Err(CloudFailure::BadResponse.error(None));
                    }
                    return Ok(CloudReply {
                        prompt_tokens: prompt_tokens
                            .unwrap_or_else(|| approx_prompt_tokens(&messages)),
                        completion_tokens: completion_tokens
                            .unwrap_or_else(|| approx_tokens(&text)),
                        text,
                        tool_calls: calls,
                        finish_reason,
                    });
                }
            }
        }
        Err(CloudFailure::BadResponse.error(None))
    }
}

#[async_trait]
impl LanguageModel for CloudLanguageModel {
    fn model_id(&self) -> Option<String> {
        Some(self.source.describe().0).filter(|m| !m.is_empty())
    }

    fn context_length(&self) -> Option<i64> {
        Some(self.source.describe().1)
    }

    fn reserve_tokens(&self) -> i64 {
        DEFAULT_RESERVE
    }

    /// Providers follow a schema closely, not strictly: callers check the answer.
    fn constrains_json(&self) -> bool {
        false
    }

    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        Ok(approx_prompt_tokens(&messages))
    }

    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        Ok(texts.iter().map(|t| approx_tokens(t)).collect())
    }

    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        options: CompleteOptions,
    ) -> LaiResult<Completion> {
        let reply = self.complete_with_tools(messages, &[], &options).await?;
        // With a schema the answer may have come as the arguments of the one function offered.
        let text = match reply.tool_calls.into_iter().next() {
            Some(call) if options.json_schema.is_some() && reply.text.trim().is_empty() => {
                call.arguments
            }
            _ => reply.text,
        };
        Ok(Completion {
            text,
            finish_reason: if reply.finish_reason == "length" {
                "length".into()
            } else {
                "stop".into()
            },
            prompt_tokens: reply.prompt_tokens,
            completion_tokens: reply.completion_tokens,
        })
    }
}

#[async_trait]
impl CloudModel for CloudLanguageModel {
    async fn configured(&self) -> bool {
        matches!(self.source.endpoint().await, Ok(Some(_)))
    }

    async fn stream(
        &self,
        messages: Vec<ChatMessage>,
        overrides: SamplingOverrides,
        json_schema: Option<String>,
    ) -> LaiResult<ChunkStream> {
        let answer = self
            .open(&messages, &overrides, json_schema.as_deref(), &[])
            .await?;
        let id = Uuid::new_v4();
        let prompt = approx_prompt_tokens(&messages);
        let mut written = 0;
        let chunk = move |text: String| GenerationChunk {
            id,
            text,
            finished: false,
            finish_reason: None,
            prompt_tokens: None,
            completion_tokens: None,
        };
        Ok(pieces(answer)
            .map(move |piece| match piece {
                Ok(Piece::Text(text)) => {
                    written += approx_tokens(&text);
                    Ok(chunk(text))
                }
                Ok(Piece::Call(_, call)) => {
                    written += approx_tokens(&call.arguments);
                    Ok(chunk(call.arguments))
                }
                Ok(Piece::End { .. }) if written == 0 => Err(CloudFailure::BadResponse.error(None)),
                Ok(Piece::End {
                    finish_reason,
                    prompt_tokens,
                    completion_tokens,
                }) => Ok(GenerationChunk {
                    finished: true,
                    finish_reason: Some(if finish_reason == "length" {
                        FinishReason::Length
                    } else {
                        FinishReason::Stop
                    }),
                    prompt_tokens: Some(prompt_tokens.unwrap_or(prompt)),
                    completion_tokens: Some(completion_tokens.unwrap_or(written)),
                    ..chunk(String::new())
                }),
                Err(failure) => Err(failure.error(None)),
            })
            .boxed())
    }
}
