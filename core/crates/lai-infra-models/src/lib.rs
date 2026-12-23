//! Infrastructure: model discovery (GGUF files and MLX directories), the GGUF header reader and the
//! engine worker host (port of `lai_core.infrastructure.models`).
//!
//! The engines themselves run in a separate Python process (`core/engines`, package
//! `lai_engines`), because MLX has no stable Rust API; [`host::SubprocessEngineHost`] talks to it
//! over JSON lines.

pub mod discovery;
pub mod embeddings;
pub mod gguf_reader;
pub mod host;
pub mod prompt_states;

pub use discovery::{CustomModelRegistry, FilesystemModelCatalog};
pub use embeddings::{resolve_embedding_model, scan_embedding_models};
pub use host::{
    EngineHostConfig, FootprintFn, SubprocessEngineHost, SubprocessEngineHostFactory, WORKER_MODULE,
};
pub use prompt_states::PromptStates;
