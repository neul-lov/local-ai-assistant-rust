//! Application layer (port of the Python package `lai_core.application`).
//!
//! Services here depend only on the contracts crate; the composition root (`lai-core`) wires them
//! to the infrastructure implementations. Every service is meant to be shared as an `Arc` and uses
//! interior locking, so all methods take `&self`.

pub mod account_service;
pub mod automation_service;
pub mod chat_service;
pub mod cloud_account;
pub mod consolidation;
pub mod content_safety;
pub mod context_manager;
pub mod cron;
pub mod dispatcher;
pub mod embedding;
pub mod embedding_reindex;
pub mod governor;
pub mod handlers;
pub mod lifecycle;
pub mod llm;
pub mod memory;
pub mod memory_export;
pub mod memory_manager;
pub mod model_service;
pub mod model_slot;
pub mod notifications;
pub mod permissions;
pub mod privacy;
pub mod routing;
pub mod scheduler_service;
pub mod screen_service;
pub mod settings_service;
pub mod tasks;

mod util;
