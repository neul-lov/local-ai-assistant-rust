//! A deterministic `LanguageModel` for tests that must control what the model "decides" (port of
//! `tests/fixtures/scripted_lm.py`).
//!
//! Agent and consolidation logic is tested against scripted replies so that every branch (bad JSON,
//! unknown tools, injected instructions, crashes between stages) is reproducible. Its token counter
//! is a stand-in (about one token per 3 characters, never zero).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::watch;

use lai_contracts::components::llm::{CompleteOptions, Completion, LanguageModel};
use lai_contracts::components::model_runtime::ChatMessage;
use lai_contracts::components::routing::RouteHint;
use lai_contracts::errors::LaiResult;

/// A reply computed from the prompt and the JSON schema (if any).
pub type ReplyFn = Arc<dyn Fn(&[ChatMessage], Option<&str>) -> String + Send + Sync>;

#[derive(Clone)]
pub enum Reply {
    Text(String),
    Func(ReplyFn),
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Reply::Text(text.into())
    }

    pub fn func(
        f: impl Fn(&[ChatMessage], Option<&str>) -> String + Send + Sync + 'static,
    ) -> Self {
        Reply::Func(Arc::new(f))
    }
}

pub fn approx_tokens(text: &str) -> i64 {
    if text.is_empty() {
        0
    } else {
        (text.chars().count() as i64 + 2) / 3
    }
}

#[derive(Clone, Debug)]
pub struct Call {
    pub messages: Vec<ChatMessage>,
    pub schema: Option<String>,
    pub title: String,
    pub route: RouteHint,
}

/// `asyncio.Event`.
pub struct Event(watch::Sender<bool>);

impl Default for Event {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}

impl Event {
    pub fn set(&self) {
        self.0.send_replace(true);
    }

    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn wait(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}

pub struct ScriptedLm {
    pub replies: Mutex<VecDeque<Reply>>,
    pub default: Mutex<Option<Reply>>,
    pub context: Option<i64>,
    pub reserve: i64,
    pub json: bool,
    pub calls: Mutex<Vec<Call>>,
    /// When set, `complete` waits for it (to hold a task mid-step).
    pub gate: Mutex<Option<Arc<Event>>>,
    pub entered: Event,
}

impl Default for ScriptedLm {
    fn default() -> Self {
        Self::new(Some(131_072), 1024)
    }
}

impl ScriptedLm {
    pub fn new(context_length: Option<i64>, reserve: i64) -> Self {
        Self {
            replies: Mutex::new(VecDeque::new()),
            default: Mutex::new(None),
            context: context_length,
            reserve,
            json: true,
            calls: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
            entered: Event::default(),
        }
    }

    pub fn set_default(&self, reply: Reply) {
        *self.default.lock().unwrap() = Some(reply);
    }

    pub fn push(&self, reply: Reply) {
        self.replies.lock().unwrap().push_back(reply);
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub fn count_messages(messages: &[ChatMessage]) -> i64 {
        messages
            .iter()
            .map(|m| approx_tokens(&m.content) + 4)
            .sum::<i64>()
            + 2
    }
}

#[async_trait]
impl LanguageModel for ScriptedLm {
    fn model_id(&self) -> Option<String> {
        Some("scripted".into())
    }

    fn context_length(&self) -> Option<i64> {
        self.context
    }

    fn reserve_tokens(&self) -> i64 {
        self.reserve
    }

    fn constrains_json(&self) -> bool {
        self.json
    }

    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        Ok(Self::count_messages(&messages))
    }

    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        Ok(texts.iter().map(|t| approx_tokens(t)).collect())
    }

    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        options: CompleteOptions,
    ) -> LaiResult<Completion> {
        self.calls.lock().unwrap().push(Call {
            messages: messages.clone(),
            schema: options.json_schema.clone(),
            title: options.title.clone(),
            route: options.route,
        });
        self.entered.set();
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let next = self.replies.lock().unwrap().pop_front();
        let reply = next
            .or_else(|| self.default.lock().unwrap().clone())
            .expect("the scripted model ran out of replies");
        let text = match reply {
            Reply::Text(text) => text,
            Reply::Func(f) => f(&messages, options.json_schema.as_deref()),
        };
        Ok(Completion {
            prompt_tokens: Self::count_messages(&messages),
            completion_tokens: approx_tokens(&text),
            finish_reason: "stop".into(),
            text,
        })
    }
}
