//! `LanguageModel` over the Model Runtime (the loaded local model, its real tokenizer).

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;

use lai_contracts::components::llm::{CompleteOptions, Completion, LanguageModel};
use lai_contracts::components::model_runtime::{ChatMessage, SamplingOverrides};
use lai_contracts::errors::{LaiError, LaiResult};

use crate::model_service::ModelService;

pub const DEFAULT_RESERVE: i64 = 1024;

pub struct RuntimeLanguageModel {
    models: Arc<ModelService>,
}

impl RuntimeLanguageModel {
    pub fn new(models: Arc<ModelService>) -> Self {
        Self { models }
    }
}

#[async_trait]
impl LanguageModel for RuntimeLanguageModel {
    fn model_id(&self) -> Option<String> {
        self.models.loaded_model_id()
    }

    fn context_length(&self) -> Option<i64> {
        self.models.context_length()
    }

    fn reserve_tokens(&self) -> i64 {
        // Python: `max_tokens() or DEFAULT_RESERVE` (0 also falls back).
        self.models
            .max_tokens()
            .filter(|n| *n != 0)
            .unwrap_or(DEFAULT_RESERVE)
    }

    fn constrains_json(&self) -> bool {
        self.models.constrains_json()
    }

    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        self.models.count_tokens(messages).await
    }

    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        self.models.count_texts(texts).await
    }

    async fn complete(
        &self,
        messages: Vec<ChatMessage>,
        options: CompleteOptions,
    ) -> LaiResult<Completion> {
        let overrides = SamplingOverrides {
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            ..SamplingOverrides::default()
        };
        let mut pieces = String::new();
        let mut stream = self
            .models
            .generate(
                messages,
                Some(overrides),
                &options.actor,
                None,
                &options.title,
                options.json_schema,
            )
            .await?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if chunk.finished {
                return Ok(Completion {
                    text: pieces,
                    finish_reason: chunk
                        .finish_reason
                        .map_or_else(|| "stop".to_string(), |r| r.as_str().to_string()),
                    prompt_tokens: chunk.prompt_tokens.unwrap_or(0),
                    completion_tokens: chunk.completion_tokens.unwrap_or(0),
                });
            }
            pieces.push_str(&chunk.text);
        }
        Err(LaiError::model("the model stopped without finishing"))
    }
}
