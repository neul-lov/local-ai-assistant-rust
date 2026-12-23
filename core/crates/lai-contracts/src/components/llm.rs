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
    let (mut ascii, mut wide) = (0_i64, 0_i64);
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            wide += 1; // Hangul, kana, Han: at most about one token each
        }
    }
    // English averages about four characters a token, code and JSON about three.
    (ascii + 2) / 3 + wide
}

/// [`approx_tokens`] of a chat prompt, with what a template adds per message.
pub fn approx_prompt_tokens(messages: &[ChatMessage]) -> i64 {
    messages
        .iter()
        .map(|m| approx_tokens(&m.content) + 6)
        .sum::<i64>()
        + 4
}
