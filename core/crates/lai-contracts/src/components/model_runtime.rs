//! Model Runtime: discovers, loads and runs local LLMs (MLX and llama.cpp) under a strict memory cap.
//!
//! Exactly one model is resident at a time. Every transition (load / unload / switch) is
//! serialized; a second transition while one is running is refused with `CONFLICT`. Before anything
//! is loaded the total memory need (weights + KV cache + engine overhead + per-generation working
//! memory) is estimated and reserved with the Resource Governor; while loaded, the engine process's
//! measured physical footprint is sampled and the engine is stopped if it ever exceeds the cap.

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::{LaiError, LaiResult};

/// Strict upper bound for all model memory (decimal gigabytes: 15 × 10^9 bytes).
pub const MODEL_MEMORY_HARD_CAP_BYTES: i64 = 15_000_000_000;
pub const MODEL_ID_PATTERN: &str = r"^[a-z0-9][a-z0-9._:-]{2,95}$";

pub fn is_valid_model_id(id: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(MODEL_ID_PATTERN).expect("valid regex"));
    RE.is_match(id)
}

crate::str_enum! {
    pub enum ModelEngine {
        Mlx = "mlx",
        LlamaCpp = "llama_cpp",
    }
}

crate::str_enum! {
    pub enum ModelFormat {
        /// Hugging Face layout (config.json + *.safetensors), loaded by mlx-lm.
        Mlx = "mlx",
        /// Single GGUF file (or first shard), loaded by llama.cpp.
        Gguf = "gguf",
    }
}

impl ModelFormat {
    pub fn engine(&self) -> ModelEngine {
        match self {
            ModelFormat::Mlx => ModelEngine::Mlx,
            ModelFormat::Gguf => ModelEngine::LlamaCpp,
        }
    }
}

crate::str_enum! {
    pub enum ModelFamily {
        Qwen35_9b = "qwen3.5-9b",
        Gemma4_12b = "gemma-4-12b",
        Other = "other",
    }
}

crate::str_enum! {
    pub enum ModelSource {
        /// Inside `<base>/models`.
        Managed = "managed",
        /// Found under a configured search path.
        SearchPath = "search_path",
        /// Registered by the user (after a file-read permission grant).
        Custom = "custom",
        /// A known target model that is not present on disk.
        Catalog = "catalog",
    }
}

/// What the memory estimator needs, read from GGUF metadata or config.json.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelArchitecture {
    pub architecture: String,
    pub layers: i64,
    /// Layers that keep a full-length KV cache (hybrid models have fewer than `layers`).
    pub kv_layers: i64,
    pub kv_heads: i64,
    pub key_dim: i64,
    pub value_dim: i64,
    pub hidden_size: i64,
    pub vocab_size: i64,
    pub native_context_length: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDescriptor {
    pub id: String,
    pub display_name: String,
    pub family: ModelFamily,
    pub engine: ModelEngine,
    pub format: ModelFormat,
    pub source: ModelSource,
    pub available: bool,
    pub path: Option<String>,
    pub size_bytes: i64,
    pub quantization: Option<String>,
    pub architecture: Option<ModelArchitecture>,
    #[serde(default)]
    pub note: Option<String>,
}

fn d_temperature() -> f64 {
    0.7
}
fn d_top_p() -> f64 {
    0.95
}
fn d_top_k() -> i64 {
    40
}
fn d_context_length() -> i64 {
    16384
}
fn d_max_tokens() -> i64 {
    1024
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceParams {
    #[serde(default = "d_temperature")]
    pub temperature: f64,
    #[serde(default = "d_top_p")]
    pub top_p: f64,
    /// 0 disables top-k filtering.
    #[serde(default = "d_top_k")]
    pub top_k: i64,
    #[serde(default = "d_context_length")]
    pub context_length: i64,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: i64,
}

impl Default for InferenceParams {
    fn default() -> Self {
        Self {
            temperature: d_temperature(),
            top_p: d_top_p(),
            top_k: d_top_k(),
            context_length: d_context_length(),
            max_tokens: d_max_tokens(),
        }
    }
}

impl InferenceParams {
    /// Field ranges plus the cross-field rule (`max_tokens < context_length`).
    pub fn validate(&self) -> LaiResult<()> {
        let ok = (0.0..=2.0).contains(&self.temperature)
            && self.top_p > 0.0
            && self.top_p <= 1.0
            && (0..=1000).contains(&self.top_k)
            && (256..=262_144).contains(&self.context_length)
            && (1..=32_768).contains(&self.max_tokens);
        if !ok {
            return Err(LaiError::validation("inference parameters out of range"));
        }
        if self.max_tokens >= self.context_length {
            return Err(LaiError::validation(
                "max_tokens must be smaller than context_length",
            ));
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------- engine options

fn d_llama_gpu_layers() -> i64 {
    -1
}
fn d_llama_batch_size() -> i64 {
    512
}
fn d_true() -> bool {
    true
}
fn d_penalty() -> f64 {
    1.0
}
fn d_mlx_cache_limit_mb() -> i64 {
    512
}
fn d_seed() -> i64 {
    -1
}

/// Largest sampling seed (both engines take a 32-bit seed).
pub const MAX_SEED: i64 = 2_147_483_647;

/// llama.cpp options (`inference.llama_cpp.*`), applied when a GGUF model is loaded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlamaCppOptions {
    /// Layers offloaded to the GPU (Metal): -1 = all, 0 = CPU only.
    #[serde(default = "d_llama_gpu_layers")]
    pub gpu_layers: i64,
    /// Prompt tokens processed per batch (`n_batch`, capped by the context length).
    #[serde(default = "d_llama_batch_size")]
    pub batch_size: i64,
    /// CPU threads; 0 = llama.cpp's own choice.
    #[serde(default)]
    pub threads: i64,
    #[serde(default)]
    pub flash_attention: bool,
    /// Map the weights from disk instead of reading them into memory.
    #[serde(default = "d_true")]
    pub use_mmap: bool,
    /// Min-p sampling (0 = off).
    #[serde(default)]
    pub min_p: f64,
    /// Repetition penalty (1.0 = off).
    #[serde(default = "d_penalty")]
    pub repeat_penalty: f64,
    /// Sampling seed: each reply starts from it, so the same prompt and settings give the same
    /// reply. -1 = a new random seed every time.
    #[serde(default = "d_seed")]
    pub seed: i64,
}

impl Default for LlamaCppOptions {
    fn default() -> Self {
        Self {
            gpu_layers: d_llama_gpu_layers(),
            batch_size: d_llama_batch_size(),
            threads: 0,
            flash_attention: false,
            use_mmap: true,
            min_p: 0.0,
            repeat_penalty: d_penalty(),
            seed: d_seed(),
        }
    }
}

/// MLX options (`inference.mlx.*`), applied when an MLX model is loaded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MlxOptions {
    /// MLX buffer cache limit in MiB (never more than 1/8 of the model memory limit; 0 = no cache).
    #[serde(default = "d_mlx_cache_limit_mb")]
    pub cache_limit_mb: i64,
    /// Min-p sampling (0 = off).
    #[serde(default)]
    pub min_p: f64,
    /// Repetition penalty (1.0 = off).
    #[serde(default = "d_penalty")]
    pub repetition_penalty: f64,
    /// Sampling seed (as for llama.cpp; -1 = random).
    #[serde(default = "d_seed")]
    pub seed: i64,
}

impl Default for MlxOptions {
    fn default() -> Self {
        Self {
            cache_limit_mb: d_mlx_cache_limit_mb(),
            min_p: 0.0,
            repetition_penalty: d_penalty(),
            seed: d_seed(),
        }
    }
}

/// Engine-specific options. Only the loaded engine's part is sent to its worker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineOptions {
    #[serde(default)]
    pub llama_cpp: LlamaCppOptions,
    #[serde(default)]
    pub mlx: MlxOptions,
}

impl EngineOptions {
    /// The same ranges as the `inference.llama_cpp.*` / `inference.mlx.*` settings.
    pub fn validate(&self) -> LaiResult<()> {
        let l = &self.llama_cpp;
        let m = &self.mlx;
        let ok = (-1..=999).contains(&l.gpu_layers)
            && (32..=4096).contains(&l.batch_size)
            && (0..=128).contains(&l.threads)
            && (0.0..=1.0).contains(&l.min_p)
            && (1.0..=2.0).contains(&l.repeat_penalty)
            && (0..=8192).contains(&m.cache_limit_mb)
            && (0.0..=1.0).contains(&m.min_p)
            && (1.0..=2.0).contains(&m.repetition_penalty)
            && (-1..=MAX_SEED).contains(&l.seed)
            && (-1..=MAX_SEED).contains(&m.seed);
        if ok {
            Ok(())
        } else {
            Err(LaiError::validation("engine options out of range"))
        }
    }

    /// The options of `engine` as the JSON object its worker receives with `load`.
    pub fn for_engine(&self, engine: ModelEngine) -> serde_json::Map<String, serde_json::Value> {
        let value = match engine {
            ModelEngine::LlamaCpp => serde_json::to_value(&self.llama_cpp),
            ModelEngine::Mlx => serde_json::to_value(&self.mlx),
        };
        match value {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    }
}

/// Per-request overrides of the loaded model's sampling parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingOverrides {
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub top_k: Option<i64>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryEstimate {
    pub weights_bytes: i64,
    pub kv_cache_bytes: i64,
    pub overhead_bytes: i64,
    /// Working memory (logits, activations) for one generation × `parallel_generations`.
    pub inference_bytes: i64,
    pub parallel_generations: i64,
    pub total_bytes: i64,
    pub budget_bytes: i64,
    pub fits: bool,
}

crate::str_enum! {
    pub enum ModelState {
        Unloaded = "unloaded",
        Loading = "loading",
        Ready = "ready",
        Generating = "generating",
        Unloading = "unloading",
        Crashed = "crashed",
        Failed = "failed",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelStatus {
    pub state: ModelState,
    pub model: Option<ModelDescriptor>,
    pub params: Option<InferenceParams>,
    pub estimate: Option<MemoryEstimate>,
    pub measured_bytes: Option<i64>,
    pub peak_measured_bytes: Option<i64>,
    pub worker_pid: Option<i64>,
    pub active_generations: i64,
    pub queued_generations: i64,
    pub loaded_at: Option<Timestamp>,
    pub last_error: Option<String>,
    pub crash_count: i64,
}

crate::str_enum! {
    pub enum MessageRole {
        System = "system",
        User = "user",
        Assistant = "assistant",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
        }
    }
}

crate::str_enum! {
    pub enum FinishReason {
        Stop = "stop",
        Length = "length",
        Cancelled = "cancelled",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationRequest {
    pub id: Uuid,
    pub messages: Vec<ChatMessage>,
    pub temperature: f64,
    pub top_p: f64,
    pub top_k: i64,
    pub max_tokens: i64,
    /// JSON Schema (serialized) the output must follow. Enforced by grammar on llama.cpp; on MLX the
    /// caller must validate the text (`EngineInfo.constrains_json` says which applies).
    #[serde(default)]
    pub json_schema: Option<String>,
    /// Pause between generation steps (ms, 0 = none; the Resource Governor's pacing). The engine
    /// is suspended during the pause and keeps its KV cache; [`EngineHost::set_pace`] changes it
    /// while the generation runs.
    #[serde(default)]
    pub pace_ms: i64,
    /// Share of the time the engine may work (percent, 100 = no limit; `inference.effort`).
    #[serde(default = "full_duty")]
    pub duty_percent: i64,
    /// Keep what the engine has read of this conversation for the next message, and start from
    /// what it kept before. `None`: nothing is written to disk.
    #[serde(default)]
    pub keep: Option<KeepState>,
}

/// See [`GenerationRequest::keep`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeepState {
    /// Where the engine's state files are.
    pub dir: String,
    /// The conversation up to the newest message, as later prompts will begin.
    pub messages: Vec<ChatMessage>,
}

fn full_duty() -> i64 {
    100
}

/// A streamed piece of text, or (`finished`) the final accounting for a generation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationChunk {
    pub id: Uuid,
    pub text: String,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub finish_reason: Option<FinishReason>,
    #[serde(default)]
    pub prompt_tokens: Option<i64>,
    #[serde(default)]
    pub completion_tokens: Option<i64>,
}

// --------------------------------------------------------------------------- engine ports

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineLoadSpec {
    pub engine: ModelEngine,
    pub format: ModelFormat,
    pub path: String,
    pub context_length: i64,
    /// Passed to the engine's allocator where supported (MLX); always enforced by measurement.
    pub memory_limit_bytes: i64,
    /// Load the model in embedding mode (Phase 8.5): the worker then answers only `embed`.
    #[serde(default)]
    pub embedding: bool,
    /// Engine-specific options (ignored in embedding mode).
    #[serde(default)]
    pub options: EngineOptions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineInfo {
    pub pid: i64,
    pub load_seconds: f64,
    pub context_length: i64,
    #[serde(default)]
    pub constrains_json: bool,
    /// Embedding mode: the vector size reported by the engine.
    #[serde(default)]
    pub dimensions: Option<i64>,
    /// Embedding mode: the pooling the engine uses (`mean`, `last`, `cls`, ...).
    #[serde(default)]
    pub pooling: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineExit {
    pub pid: i64,
    pub returncode: Option<i64>,
    /// True when the core asked the engine to stop (unload / kill), false for crashes.
    pub expected: bool,
    pub detail: String,
}

pub type ChunkStream = BoxStream<'static, LaiResult<GenerationChunk>>;
pub type ExitHandler = Box<dyn Fn(EngineExit) + Send + Sync>;

/// One engine process holding one model. Created per load, discarded after unload or crash.
#[async_trait]
pub trait EngineHost: Send + Sync {
    fn pid(&self) -> Option<i64>;
    fn alive(&self) -> bool;
    /// Start the engine process and load the model; `ModelLoadError` / `ModelCrashedError` on failure.
    async fn load(&self, spec: EngineLoadSpec) -> LaiResult<EngineInfo>;
    /// Stream chunks; the last one has `finished = true`. Dropping the stream cancels generation.
    async fn generate(&self, request: GenerationRequest) -> LaiResult<ChunkStream>;
    async fn cancel(&self, generation_id: Uuid);
    /// Change the pause between generation steps of a running generation (ms) and the share of
    /// the time the engine may work (percent). Engines without
    /// pacing ignore it; an unknown or finished generation is ignored.
    async fn set_pace(&self, generation_id: Uuid, pace_ms: i64, duty_percent: i64) {
        let _ = (generation_id, pace_ms, duty_percent);
    }
    /// Exact prompt tokens of `messages` with the model's own tokenizer and chat template.
    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64>;
    /// Exact tokens of each text with the model's own tokenizer (no template).
    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>>;
    /// Embedding mode: one vector per text. Dropping the future cancels the batch.
    async fn embed(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>> {
        let _ = texts;
        Err(LaiError::model("this engine has no embedding mode"))
    }
    /// Graceful unload; escalates to SIGKILL after `timeout` seconds.
    async fn shutdown(&self, timeout: f64);
    fn kill(&self, reason: &str);
    /// Measured physical footprint (incl. GPU allocations on Apple silicon) of the engine process.
    fn resident_bytes(&self) -> Option<i64>;
    fn set_exit_handler(&self, handler: ExitHandler);
}

pub trait EngineHostFactory: Send + Sync {
    fn create(&self) -> std::sync::Arc<dyn EngineHost>;
}

#[async_trait]
pub trait ModelCatalog: Send + Sync {
    /// All usable models on disk plus known targets that are missing (`available = false`).
    async fn discover(&self) -> LaiResult<Vec<ModelDescriptor>>;
    /// Inspect a user-chosen file or directory.
    async fn describe_path(&self, path: &str) -> LaiResult<ModelDescriptor>;
    async fn register_custom(&self, descriptor: ModelDescriptor, actor: &str) -> LaiResult<()>;
    async fn unregister_custom(&self, model_id: &str) -> LaiResult<bool>;
}
