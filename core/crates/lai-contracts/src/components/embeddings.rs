//! Phase 8.5: Korean sentence embeddings for long-term memory.
//!
//! A local GGUF embedding model (Qwen3-Embedding-0.6B, bge-m3, ...) under
//! `<base>/models/embeddings/` runs in its own engine worker (llama.cpp embedding mode). Its memory
//! is an *evictable* lease inside the 15 GB model budget: the chat/generation model always wins,
//! so the embedding worker is evicted (killed, lease released) whenever a generation model needs
//! the room, and its own reservation is denied rather than pushing anything out. The vectors feed
//! the hybrid (FTS5 + vector, reciprocal rank fusion) memory search; a resumable, cancellable
//! batch job (re)embeds memories that have no vector for the current model or a stale one.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;

/// Default `memory.embedding_model_id`: matched against the GGUF file names (case-insensitive,
/// exact stem or stem prefix such as `qwen3-embedding-0.6b-q8_0`).
pub const DEFAULT_EMBEDDING_MODEL_ID: &str = "qwen3-embedding-0.6b";

/// The folder under the models directory that holds embedding models (never offered as chat models).
pub const EMBEDDINGS_DIR: &str = "embeddings";

/// An embedding model found on disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingModelInfo {
    /// Lower-case file stem, e.g. `qwen3-embedding-0.6b-q8_0`.
    pub id: String,
    pub path: String,
    pub size_bytes: i64,
    pub architecture: String,
    /// The vector size (`<arch>.embedding_length`).
    pub dimensions: i64,
    /// Trained context (`<arch>.context_length`).
    pub context_length: i64,
    /// `<arch>.pooling_type` when the GGUF declares one (`mean`, `cls`, `last`).
    #[serde(default)]
    pub pooling: Option<String>,
}

crate::str_enum! {
    /// The embedding worker's lifecycle.
    pub enum EmbeddingWorkerState {
        /// `memory.embeddings_enabled` is off.
        Disabled = "disabled",
        /// No GGUF matches `memory.embedding_model_id`.
        Unavailable = "unavailable",
        /// Not running; loads on the next embedding request.
        Idle = "idle",
        Loading = "loading",
        Ready = "ready",
        /// Killed to make room for the chat/generation model (or a cap breach); reloads on demand.
        Evicted = "evicted",
        /// The last load or embedding failed (`last_error`).
        Failed = "failed",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingWorkerStatus {
    pub state: EmbeddingWorkerState,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub pid: Option<i64>,
    /// Measured physical footprint of the worker process.
    #[serde(default)]
    pub resident_bytes: Option<i64>,
    /// Bytes reserved in the model memory budget (0 when not loaded).
    pub lease_bytes: i64,
    /// Times the worker was evicted for the chat model, a cap breach or pressure since start.
    pub evictions: i64,
    #[serde(default)]
    pub last_error: Option<String>,
}

crate::str_enum! {
    pub enum ReindexJobStatus {
        Running = "running",
        /// Waiting: a generation is running, the system is under pressure or the budget is taken.
        Paused = "paused",
        Completed = "completed",
        Cancelled = "cancelled",
        Failed = "failed",
    }
}

/// A batch (re)embedding job. Persisted, so it resumes after a core restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingReindexJob {
    pub id: Uuid,
    pub model_id: String,
    pub status: ReindexJobStatus,
    /// Memories to embed when the job started (or resumed).
    pub total: i64,
    pub done: i64,
    /// Memories that failed to embed (skipped; retried by the next job).
    pub failed: i64,
    /// Re-embed every memory, not just missing or stale ones.
    pub force: bool,
    #[serde(default)]
    pub pause_reason: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub started_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
}

/// `memory.embeddings_status` / `memory.reindex_embeddings` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingsStatus {
    pub enabled: bool,
    /// The `memory.embedding_model_id` setting.
    pub model_id: String,
    /// The model it resolves to, if any.
    #[serde(default)]
    pub model: Option<EmbeddingModelInfo>,
    /// Every embedding model found under `models/embeddings/`.
    pub available_models: Vec<EmbeddingModelInfo>,
    pub worker: EmbeddingWorkerStatus,
    /// Searchable memories (candidate, active, disputed).
    pub eligible: i64,
    /// Searchable memories with an up-to-date vector of the current model.
    pub indexed: i64,
    /// Searchable memories without one (missing, outdated content or another dimension).
    pub stale: i64,
    #[serde(default)]
    pub job: Option<EmbeddingReindexJob>,
}

/// Coverage of the stored vectors for one model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingCoverage {
    pub eligible: i64,
    pub indexed: i64,
    pub stale: i64,
}

/// A memory whose vector must be (re)computed.
#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddingWork {
    pub memory_id: i64,
    pub uid: Uuid,
    pub content: String,
}

/// Storage of memory vectors and of the reindex job (implemented by the SQLite memory store).
#[async_trait::async_trait]
pub trait EmbeddingIndexStore: Send + Sync {
    /// Coverage of the searchable memories by vectors of `model` with `dim` dimensions whose
    /// content hash matches the memory's current content.
    async fn coverage(&self, model: &str, dim: i64) -> crate::errors::LaiResult<EmbeddingCoverage>;
    /// Up to `limit` searchable memories with id > `after_id` that need a vector (all of them with
    /// `force`), in id order, and the last id examined (the next cursor; `None` at the end).
    async fn pending(
        &self,
        model: &str,
        dim: i64,
        after_id: i64,
        limit: i64,
        force: bool,
    ) -> crate::errors::LaiResult<(Vec<EmbeddingWork>, Option<i64>)>;
    /// Upsert one vector; `false` when the memory no longer exists.
    async fn put_vector(
        &self,
        memory_id: i64,
        model: &str,
        dim: i64,
        vector: Vec<u8>,
        content_sha256: &str,
    ) -> crate::errors::LaiResult<bool>;
    /// Delete the vectors of every other model (after a model change). Returns rows removed.
    async fn purge_other_models(&self, keep_model: &str) -> crate::errors::LaiResult<i64>;
    async fn save_job(
        &self,
        job: &EmbeddingReindexJob,
        cursor: i64,
    ) -> crate::errors::LaiResult<()>;
    /// The most recently started job and its cursor.
    async fn latest_job(&self) -> crate::errors::LaiResult<Option<(EmbeddingReindexJob, i64)>>;
}

/// Lower-case hex SHA-256 of a memory's content: what `memory_embeddings.content_sha256` holds.
pub fn content_sha256(content: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(content.as_bytes()))
}
