//! The narrow language-model port used by the agent and the context lifecycle (implemented over the
//! Model Runtime; tests may substitute a scripted model where the model's choices must be fixed).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::components::model_runtime::ChatMessage;
use crate::components::routing::RouteHint;
use crate::errors::LaiResult;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub text: String,
    pub finish_reason: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

/// Keyword arguments of [`LanguageModel::complete`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompleteOptions {
    pub actor: String,
    pub title: String,
    pub json_schema: Option<String>,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    /// Whether the messages may go to a cloud model. Default: no.
    pub route: RouteHint,
    /// The system message is the app's own text, the same for every request of its kind and with
    /// no words of the user: the large local model may keep what it read of it for the next one.
    pub fixed_system: bool,
}

impl CompleteOptions {
    pub fn new(actor: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            actor: actor.into(),
            title: title.into(),
            ..Self::default()
        }
    }
}

#[async_trait]
pub trait LanguageModel: Send + Sync {
    fn model_id(&self) -> Option<String>;
    fn context_length(&self) -> Option<i64>;
    /// Tokens kept free for the reply (the loaded model's `max_tokens`).
    fn reserve_tokens(&self) -> i64;
    fn constrains_json(&self) -> bool;
    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64>;
    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>>;
    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        options: CompleteOptions,
    ) -> LaiResult<Completion>;
}

/// A token count without a tokenizer, used while no local model is loaded (the cloud's tokenizers
/// are not available here). It is meant to be a little too high, so a prompt sized with it also
/// fits the local model that may have to take over.
pub fn approx_tokens(text: &str) -> i64 {
    // In tenths of a token, measured with the local models' tokenizer.
    let tenths: i64 = text
        .chars()
        .map(|c| match c {
            '0'..='9' => 12, // one token each, and the breaks around them
            'a'..='z' => 3,
            ' ' => 4,
            'A'..='Z' => 6,
            _ if c.is_ascii() => 7,
            '가'..='힣' => 8,
            '\u{10000}'.. => 30, // emoji
            _ => 15,
        })
        .sum();
    (tenths + 9) / 10
}

/// [`approx_tokens`] of a chat prompt, with what a template adds per message.
pub fn approx_prompt_tokens(messages: &[ChatMessage]) -> i64 {
    messages
        .iter()
        .map(|m| approx_tokens(&m.content) + 6)
        .sum::<i64>()
        + 4
}
