//! Cloud models behind an OpenAI-compatible chat API (Groq, OpenRouter, Gemini, or any server that
//! speaks the same protocol).
//!
//! * [`CloudLanguageModel`] is the [`LanguageModel`] the router falls back *from*: streaming chat
//!   completions, JSON-schema answers, tool calls.
//! * Every failure is one of [`CloudFailure`], so the router can hand the same messages to a local
//!   model. Errors and logs hold the kind and the HTTP status only: never the key, the address, the
//!   request or anything the provider wrote.
//! * This crate sends what it is given. What may be sent is decided by the router in
//!   `lai-application`, the only holder of this model.
//!
//! [`LanguageModel`]: lai_contracts::components::llm::LanguageModel
//! [`CloudFailure`]: lai_contracts::components::routing::CloudFailure

mod model;
mod sse;
mod wire;

pub use model::{CloudLanguageModel, CloudReply, TimeoutSource};
pub use wire::{base_url, is_loopback, ToolCall, ToolDefinition};
