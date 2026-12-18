//! The narrow language-model port used by the agent and the context lifecycle (implemented over the
//! Model Runtime; tests may substitute a scripted model where the model's choices must be fixed).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::components::model_runtime::ChatMessage;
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
