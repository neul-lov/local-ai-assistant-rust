//! Registry of runtime settings persisted in SQLite (`settings` table).
//!
//! Only registered keys may be stored, each validated by its type. Authentication secrets must
//! never be stored in SQLite; keys that look like secrets are rejected even if someone registers
//! them by mistake.
//!
//! Validation mirrors Pydantic's `TypeAdapter.validate_python(value, strict=...)` for the types used
//! here, including its error messages (which are passed to clients in error details).

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::base::JsonValue;
use crate::browser_policy::{parse_pattern, py_repr};

pub const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "credential",
    "api_key",
    "apikey",
    "private_key",
    "cookie",
    "oauth",
    "bearer",
    "access_token",
    "refresh_token",
    "auth_token",
    "id_token",
    "session_token",
];
/// A key whose last segment is one of these is treated as a secret (e.g. `ipc.token`).
pub const SECRET_KEY_SUFFIXES: &[&str] = &["token", "tokens", "key", "pin"];

pub fn looks_like_secret_key(key: &str) -> bool {
    let lowered = key.to_lowercase();
    if SECRET_KEY_FRAGMENTS.iter().any(|f| lowered.contains(f)) {
        return true;
    }
    // re.split(r"[._\-]+", lowered), empty segments dropped
    lowered
        .split(['.', '_', '-'])
        .filter(|s| !s.is_empty())
        .last()
        .is_some_and(|last| SECRET_KEY_SUFFIXES.contains(&last))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingDefinition {
    pub key: String,
    pub description: String,
    pub default: JsonValue,
}

/// The type (with constraints) a setting's value must have.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingType {
    Bool,
    Str,
    /// `Annotated[int, Field(ge=min, le=max)]`.
    Int {
        min: i64,
        max: i64,
    },
    /// `Annotated[float, Field(ge|gt=min, le=max)]`.
    Float {
        min: f64,
        min_exclusive: bool,
        max: f64,
    },
    /// `Literal[...]`.
    Choice(&'static [&'static str]),
    /// `list[Annotated[str, Field(min_length, max_length)]]` with at most `max_items` items; with
    /// `origin_patterns` each item must also parse as a browser origin pattern.
    StrList {
        item_min: usize,
        item_max: usize,
        max_items: usize,
        origin_patterns: bool,
    },
}

/// Validator of one setting (Python's `TypeAdapter`).
#[derive(Clone, Debug, PartialEq)]
pub struct SettingAdapter {
    pub kind: SettingType,
}

fn num_display(value: f64) -> String {
    // pydantic-core formats float constraints with Rust's `Display` (2.0 -> "2").
    format!("{value}")
}

/// Pydantic's lax bool strings (case-insensitive, no whitespace stripping).
fn lax_bool_from_str(text: &str) -> Option<bool> {
    match text.to_lowercase().as_str() {
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        _ => None,
    }
}

impl SettingAdapter {
    /// Validate `value`; the validated (normalized) value, or Pydantic's error messages.
    ///
    /// `strict = true` is what writes use; `strict = false` is the lax check of stored values.
    pub fn validate(&self, value: &JsonValue, strict: bool) -> Result<JsonValue, Vec<String>> {
        match &self.kind {
            SettingType::Bool => validate_bool(value, strict)
                .map(JsonValue::Bool)
                .map_err(|e| vec![e]),
            SettingType::Str => match value {
                JsonValue::String(s) => Ok(JsonValue::String(s.clone())),
                _ => Err(vec!["Input should be a valid string".into()]),
            },
            SettingType::Int { min, max } => {
                let n = validate_int(value, strict).map_err(|e| vec![e])?;
                if n > *max as i128 {
                    return Err(vec![format!("Input should be less than or equal to {max}")]);
                }
                if n < *min as i128 {
                    return Err(vec![format!(
                        "Input should be greater than or equal to {min}"
                    )]);
                }
                Ok(json!(n as i64))
            }
            SettingType::Float {
                min,
                min_exclusive,
                max,
            } => {
                let x = validate_float(value, strict).map_err(|e| vec![e])?;
                if !(x <= *max) {
                    return Err(vec![format!(
                        "Input should be less than or equal to {}",
                        num_display(*max)
                    )]);
                }
                if *min_exclusive && !(x > *min) {
                    return Err(vec![format!(
                        "Input should be greater than {}",
                        num_display(*min)
                    )]);
                }
                if !*min_exclusive && !(x >= *min) {
                    return Err(vec![format!(
                        "Input should be greater than or equal to {}",
                        num_display(*min)
                    )]);
                }
                Ok(json!(x))
            }
            SettingType::Choice(choices) => match value {
                JsonValue::String(s) if choices.contains(&s.as_str()) => Ok(value.clone()),
                _ => Err(vec![format!("Input should be {}", literal_list(choices))]),
            },
            SettingType::StrList {
                item_min,
                item_max,
                max_items,
                origin_patterns,
            } => {
                let JsonValue::Array(items) = value else {
                    return Err(vec!["Input should be a valid list".into()]);
                };
                let mut errors = Vec::new();
                let mut out = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    if index >= *max_items {
                        errors.push(format!(
                            "List should have at most {max_items} item{} after validation, not {}",
                            if *max_items == 1 { "" } else { "s" },
                            items.len()
                        ));
                        break;
                    }
                    let JsonValue::String(text) = item else {
                        errors.push("Input should be a valid string".into());
                        continue;
                    };
                    let n = text.chars().count();
                    if n < *item_min {
                        errors.push(format!(
                            "String should have at least {item_min} character{}",
                            if *item_min == 1 { "" } else { "s" }
                        ));
                        continue;
                    }
                    if n > *item_max {
                        errors.push(format!(
                            "String should have at most {item_max} character{}",
                            if *item_max == 1 { "" } else { "s" }
                        ));
                        continue;
                    }
                    if *origin_patterns {
                        if let Err(e) = parse_pattern(text) {
                            errors.push(format!("Value error, {e}"));
                            continue;
                        }
                    }
                    out.push(JsonValue::String(text.clone()));
                }
                if errors.is_empty() {
                    Ok(JsonValue::Array(out))
                } else {
                    Err(errors)
                }
            }
        }
    }
}

fn literal_list(choices: &[&str]) -> String {
    let quoted: Vec<String> = choices.iter().map(|c| py_repr(c)).collect();
    match quoted.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

fn validate_bool(value: &JsonValue, strict: bool) -> Result<bool, String> {
    const INVALID: &str = "Input should be a valid boolean";
    const UNINTERPRETABLE: &str = "Input should be a valid boolean, unable to interpret input";
    match value {
        JsonValue::Bool(b) => Ok(*b),
        _ if strict => Err(INVALID.into()),
        JsonValue::Number(n) => match n.as_f64() {
            Some(x) if x == 0.0 => Ok(false),
            Some(x) if x == 1.0 => Ok(true),
            _ => Err(UNINTERPRETABLE.into()),
        },
        JsonValue::String(s) => lax_bool_from_str(s).ok_or_else(|| UNINTERPRETABLE.into()),
        _ => Err(INVALID.into()),
    }
}

fn validate_int(value: &JsonValue, strict: bool) -> Result<i128, String> {
    const INVALID: &str = "Input should be a valid integer";
    match value {
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(i128::from(i));
            }
            if let Some(u) = n.as_u64() {
                return Ok(i128::from(u));
            }
            if strict {
                return Err(INVALID.into());
            }
            let x = n.as_f64().unwrap_or(f64::NAN);
            if !x.is_finite() {
                return Err(INVALID.into());
            }
            if x.fract() != 0.0 {
                return Err(
                    "Input should be a valid integer, got a number with a fractional part".into(),
                );
            }
            Ok(x as i128)
        }
        _ if strict => Err(INVALID.into()),
        JsonValue::Bool(b) => Ok(i128::from(*b)),
        JsonValue::String(s) => {
            let t = s.trim();
            let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
            let (whole, frac) = match unsigned.split_once('.') {
                Some((w, f)) => (w, Some(f)),
                None => (unsigned, None),
            };
            let ok = !whole.is_empty()
                && whole.bytes().all(|b| b.is_ascii_digit())
                && frac.map_or(true, |f| f.bytes().all(|b| b == b'0'));
            if !ok {
                return Err(
                    "Input should be a valid integer, unable to parse string as an integer".into(),
                );
            }
            let n: i128 = whole
                .parse()
                .map_err(|_| "Input should be a valid integer".to_string())?;
            Ok(if t.starts_with('-') { -n } else { n })
        }
        _ => Err(INVALID.into()),
    }
}

fn validate_float(value: &JsonValue, strict: bool) -> Result<f64, String> {
    const INVALID: &str = "Input should be a valid number";
    match value {
        JsonValue::Number(n) => n.as_f64().ok_or_else(|| INVALID.into()),
        _ if strict => Err(INVALID.into()),
        JsonValue::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        JsonValue::String(s) => s.trim().parse::<f64>().map_err(|_| {
            "Input should be a valid number, unable to parse string as a number".into()
        }),
        _ => Err(INVALID.into()),
    }
}

/// One entry of the registry.
#[derive(Clone, Debug, PartialEq)]
pub struct RegisteredSetting {
    pub definition: SettingDefinition,
    pub adapter: SettingAdapter,
}

const ORIGIN_LIST: SettingType = SettingType::StrList {
    item_min: 1,
    item_max: 255,
    max_items: 200,
    origin_patterns: true,
};

fn registry() -> Vec<RegisteredSetting> {
    use SettingType as T;
    let mut out: Vec<RegisteredSetting> = Vec::new();
    let mut register = |key: &str, kind: SettingType, default: JsonValue, description: &str| {
        assert!(
            !looks_like_secret_key(key),
            "setting key {key:?} looks like a secret; secrets belong in the Keychain"
        );
        let adapter = SettingAdapter { kind };
        if let Err(errors) = adapter.validate(&default, true) {
            panic!("invalid default for setting {key:?}: {errors:?}");
        }
        out.push(RegisteredSetting {
            definition: SettingDefinition {
                key: key.into(),
                description: description.into(),
                default,
            },
            adapter,
        });
    };

    register(
        "ui.launch_at_login",
        T::Bool,
        json!(false),
        "Start the menu bar app at login.",
    );
    register(
        "ui.show_notifications",
        T::Bool,
        json!(true),
        "Show user notifications from the assistant.",
    );
    register(
        "memory.context_token_budget",
        T::Int {
            min: 4_000,
            max: 100_000,
        },
        json!(100_000),
        "Active context limit in tokens (never above 100 000 or the model's context length).",
    );
    register(
        "scheduler.enabled",
        T::Bool,
        json!(true),
        "Allow the background task scheduler to run scheduled tasks.",
    );
    // --- Phase 2: model & inference
    register(
        "model.default_id",
        T::Str,
        json!(""),
        "Default local model: loaded for requests that stay on this Mac (unless \
         routing.worker_model_id names another), and at startup when model.load_on_startup is on.",
    );
    register(
        "model.load_on_startup",
        T::Bool,
        json!(false),
        "Load model.default_id when the core starts.",
    );
    register(
        "inference.temperature",
        T::Float {
            min: 0.0,
            min_exclusive: false,
            max: 2.0,
        },
        json!(0.7),
        "Sampling temperature.",
    );
    register(
        "inference.top_p",
        T::Float {
            min: 0.0,
            min_exclusive: true,
            max: 1.0,
        },
        json!(0.95),
        "Nucleus sampling top-p.",
    );
    register(
        "inference.top_k",
        T::Int { min: 0, max: 1000 },
        json!(40),
        "Top-k sampling (0 = off).",
    );
    register(
        "inference.context_length",
        T::Int {
            min: 256,
            max: 262_144,
        },
        json!(16384),
        "Context window (tokens) allocated when a model is loaded.",
    );
    register(
        "inference.max_response_length",
        T::Int {
            min: 1,
            max: 32_768,
        },
        json!(1024),
        "Maximum tokens generated per reply (named so it is not mistaken for a secret token key).",
    );
    register(
        "inference.effort",
        T::Choice(crate::components::governor::EFFORT_LEVELS),
        json!("very_low"),
        "How hard the large local model works. Below high it lets the GPU and CPU rest between steps, so \
         replies use less computing power and arrive more slowly. The answers stay as good. \
         Applies at once, also to a running reply.",
    );
    // --- engine-specific options (applied when a model is next loaded)
    register(
        "inference.llama_cpp.gpu_layers",
        T::Int { min: -1, max: 999 },
        json!(-1),
        "llama.cpp: layers offloaded to the GPU (-1 = all, 0 = CPU only). Applies on the next load.",
    );
    register(
        "inference.llama_cpp.batch_size",
        T::Int { min: 32, max: 4096 },
        json!(512),
        "llama.cpp: prompt tokens processed per batch. Applies on the next load.",
    );
    register(
        "inference.llama_cpp.threads",
        T::Int { min: 0, max: 128 },
        json!(0),
        "llama.cpp: CPU threads (0 = automatic). Applies on the next load.",
    );
    register(
        "inference.llama_cpp.flash_attention",
        T::Bool,
        json!(false),
        "llama.cpp: use flash attention. Applies on the next load.",
    );
    register(
        "inference.llama_cpp.use_mmap",
        T::Bool,
        json!(true),
        "llama.cpp: map the weights from disk instead of reading them into memory. Applies on the next load.",
    );
    register(
        "inference.llama_cpp.min_p",
        T::Float {
            min: 0.0,
            min_exclusive: false,
            max: 1.0,
        },
        json!(0.0),
        "llama.cpp: min-p sampling (0 = off). Applies on the next load.",
    );
    register(
        "inference.llama_cpp.repeat_penalty",
        T::Float {
            min: 1.0,
            min_exclusive: false,
            max: 2.0,
        },
        json!(1.0),
        "llama.cpp: repetition penalty (1.0 = off). Applies on the next load.",
    );
    register(
        "inference.llama_cpp.seed",
        T::Int {
            min: -1,
            max: 2_147_483_647,
        },
        json!(-1),
        "llama.cpp: sampling seed; the same prompt gives the same reply (-1 = random). Applies on the \
         next load.",
    );
    register(
        "inference.mlx.cache_limit_mb",
        T::Int { min: 0, max: 8192 },
        json!(512),
        "MLX: buffer cache limit in MiB (at most 1/8 of the model memory limit). Applies on the next load.",
    );
    register(
        "inference.mlx.min_p",
        T::Float {
            min: 0.0,
            min_exclusive: false,
            max: 1.0,
        },
        json!(0.0),
        "MLX: min-p sampling (0 = off). Applies on the next load.",
    );
    register(
        "inference.mlx.repetition_penalty",
        T::Float {
            min: 1.0,
            min_exclusive: false,
            max: 2.0,
        },
        json!(1.0),
        "MLX: repetition penalty (1.0 = off). Applies on the next load.",
    );
    register(
        "inference.mlx.seed",
        T::Int {
            min: -1,
            max: 2_147_483_647,
        },
        json!(-1),
        "MLX: sampling seed; the same prompt gives the same reply (-1 = random). Applies on the next \
         load.",
    );
    // --- resources
    register(
        "resources.model_memory_budget_bytes",
        T::Int {
            min: 1_000_000_000,
            max: 15_000_000_000,
        },
        json!(15_000_000_000_i64),
        "Total model memory budget; can be lowered, never raised above the 15 GB hard cap.",
    );
    register(
        "resources.adaptive_throttling",
        T::Bool,
        json!(true),
        "Watch memory pressure, CPU, temperature and battery, and slow the assistant's own work \
         down under load (the model memory cap is never raised).",
    );
    // --- screen privacy
    register(
        "screen.capture_enabled",
        T::Bool,
        json!(false),
        "Allow the assistant to capture the screen.",
    );
    register(
        "screen.excluded_apps",
        T::StrList {
            item_min: 1,
            item_max: 255,
            max_items: 200,
            origin_patterns: false,
        },
        json!(["com.apple.keychainaccess", "com.apple.Passwords"]),
        "Bundle identifiers whose windows are never captured.",
    );
    register(
        "screen.redact_secure_fields",
        T::Bool,
        json!(true),
        "Black out password fields in captures.",
    );
    register(
        "screen.retention_hours",
        T::Int { min: 0, max: 168 },
        json!(0),
        "How long screen captures are kept (0 = discard immediately after use).",
    );
    register(
        "screen.capture_interval_seconds",
        T::Int { min: 0, max: 3600 },
        json!(30),
        "Capture the screen every this many seconds while capture is on (0 = only when asked).",
    );
    // --- accounts
    register(
        "accounts.require_send_approval",
        T::Bool,
        json!(true),
        "Ask before sending mail or changing calendars (always on: every send or change asks).",
    );
    register(
        "accounts.read_only",
        T::Bool,
        json!(true),
        "Only read from linked accounts until changed.",
    );
    // --- permissions
    register(
        "permissions.approval_timeout_seconds",
        T::Int { min: 10, max: 3600 },
        json!(120),
        "Pending approvals are denied after this many seconds.",
    );
    // --- memory
    register(
        "memory.persist_chat",
        T::Bool,
        json!(true),
        "Store chat history in the local database.",
    );
    register(
        "memory.retention_days",
        T::Int { min: 0, max: 3650 },
        json!(0),
        "Delete chat messages older than this many days (0 = keep).",
    );
    register(
        "memory.auto_consolidate",
        T::Bool,
        json!(true),
        "Consolidate the context into long-term memory in the background at the prepare threshold.",
    );
    register(
        "memory.retrieval_max_items",
        T::Int { min: 0, max: 50 },
        json!(8),
        "Verified memories recalled into each prompt (at most 8 % of the context).",
    );
    register(
        "memory.agent_can_read_sensitive",
        T::Bool,
        json!(false),
        "Let agent tasks read memories classified as sensitive (health, finance, ...).",
    );
    register(
        "memory.embeddings_enabled",
        T::Bool,
        json!(true),
        "Embed memories with the local embedding model for semantic (hybrid) recall.",
    );
    register(
        "memory.embedding_model_id",
        T::Str,
        json!(crate::components::embeddings::DEFAULT_EMBEDDING_MODEL_ID),
        "Embedding model under models/embeddings/ (file name or its prefix).",
    );
    // --- AI engine power and chat tools
    register(
        "engine.enabled",
        T::Bool,
        json!(true),
        "AI engine power. Off stops the chat and embedding models, cancels running replies and \
         agent tasks, and keeps every AI feature off (scheduled AI tasks wait) until it is turned \
         back on.",
    );
    register(
        "chat.tools_enabled",
        T::Bool,
        json!(true),
        "Let the chat use tools (memory, web search, browser, apps, screen, accounts) when a \
         request needs them. Side effects still need your approval.",
    );
    register(
        "chat.tools_max_steps",
        T::Int { min: 1, max: 20 },
        json!(6),
        "Planning steps the chat may use for tools before it answers.",
    );
    register(
        "web.search_enabled",
        T::Bool,
        json!(true),
        "Let the assistant search the web. Search queries leave this Mac and go to the provider; \
         a chat that stays on this Mac asks first.",
    );
    register(
        "web.search_provider",
        T::Choice(&["auto", "wikipedia", "brave", "searxng"]),
        json!("auto"),
        "Web search provider. auto: Brave Search when an API key is saved, else SearXNG when an \
         instance URL is set, else Wikipedia.",
    );
    register(
        "web.searxng_url",
        T::Str,
        json!(""),
        "Base URL of a SearXNG instance you trust (its JSON API must be enabled).",
    );
    register(
        "web.wikipedia_language",
        T::Choice(&["ko", "en", "ja", "zh", "de", "fr", "es"]),
        json!("ko"),
        "Wikipedia language used by web search without an API key.",
    );
    register(
        "automation.ui_control_enabled",
        T::Bool,
        json!(false),
        "Let agent tasks and the chat read and operate other apps' windows (click, type, keys, \
         scroll) through Accessibility. Each app needs your approval; sending, deleting, buying \
         and submitting need a fresh confirmation every time.",
    );
    // --- hybrid model routing
    register(
        "routing.mode",
        T::Choice(&["hybrid", "cloud_first", "local_only"]),
        json!("hybrid"),
        "Which model answers. hybrid: a free cloud model, with short small talk answered by the \
         tiny local model. cloud_first: every request that is not private goes to the cloud. \
         local_only: nothing goes to a cloud model, and a conversation held in this mode stays on \
         this Mac after the mode changes. Requests about the screen, accounts or passwords, and \
         conversations marked local-only, stay on this Mac in every mode.",
    );
    register(
        "routing.cloud_provider",
        T::Choice(&["groq", "openrouter", "gemini", "custom"]),
        json!("groq"),
        "Cloud provider (OpenAI-compatible API). Each has its own key, kept in the Keychain.",
    );
    register(
        "routing.cloud_base_url",
        T::Str,
        json!(""),
        "Base URL of a custom provider, e.g. https://example.com/v1 (https, or http on this Mac). \
         Used only when the provider is custom.",
    );
    register(
        "routing.cloud_model",
        T::Str,
        json!(""),
        "Model name at the cloud provider. Empty: the provider's suggested free model.",
    );
    register(
        "routing.cloud_connected",
        T::Str,
        json!(""),
        "Providers a key was saved for (kept by the app, not meant to be edited). Without an entry \
         here the Keychain is not asked.",
    );
    register(
        "routing.cloud_timeout_seconds",
        T::Int { min: 5, max: 120 },
        json!(30),
        "How long to wait for the cloud model's next piece of an answer before the local model \
         takes over.",
    );
    register(
        "routing.router_model_id",
        T::Str,
        json!(""),
        "Tiny local model (0.8B to 1.5B, at most 1.2 GB) that sorts requests and writes chat \
         titles while a chat is in use. Empty: fixed rules sort requests, chats get no title.",
    );
    register(
        "routing.router_idle_minutes",
        T::Int { min: 1, max: 240 },
        json!(1),
        "Unload the tiny model after this long without use. Closing the chat unloads it at once.",
    );
    register(
        "routing.worker_model_id",
        T::Str,
        json!(""),
        "Large local model, loaded only while a request needs it (private, offline, or the cloud \
         limit is used up). Empty: model.default_id.",
    );
    register(
        "routing.worker_idle_seconds",
        T::Int { min: 0, max: 3600 },
        json!(0),
        "Keep a large local model that was loaded for a request this long after the work ends. \
         0 unloads it at once.",
    );
    register(
        "routing.loaded_idle_minutes",
        T::Int { min: 0, max: 1440 },
        json!(1),
        "Unload a local model you loaded yourself after this long without use (0 = never).",
    );
    register(
        "routing.auto_titles",
        T::Bool,
        json!(true),
        "Let the tiny local model write a title for a new chat.",
    );
    // --- agent
    register(
        "agent.max_steps",
        T::Int { min: 1, max: 100 },
        json!(12),
        "Planning steps per agent task.",
    );
    register(
        "agent.max_tool_calls",
        T::Int { min: 1, max: 200 },
        json!(24),
        "Tool calls per agent task.",
    );
    register(
        "agent.tool_timeout_seconds",
        T::Int { min: 1, max: 120 },
        json!(30),
        "Upper bound on any single tool call (also covers waiting for the user to pause before automation).",
    );
    // --- scheduled tasks
    register(
        "scheduler.max_concurrent_tasks",
        T::Int { min: 1, max: 4 },
        json!(1),
        "Scheduled tasks allowed to run at the same time.",
    );
    register(
        "scheduler.run_on_battery",
        T::Bool,
        json!(false),
        "Run scheduled tasks on battery power.",
    );
    // --- startup / UI
    register(
        "ui.appearance",
        T::Choice(&["system", "light", "dark"]),
        json!("system"),
        "Menu bar UI appearance.",
    );
    register(
        "ui.chat_hotkey",
        T::Choice(&[
            "option+space",
            "control+option+space",
            "command+shift+space",
            "off",
        ]),
        json!("control+option+space"),
        "Global shortcut that toggles the chat panel.",
    );
    register(
        "ui.dashboard_hotkey",
        T::Choice(&["control+option+d", "command+shift+d", "off"]),
        json!("control+option+d"),
        "Global shortcut that opens the task dashboard.",
    );
    register(
        "ui.start_core_with_app",
        T::Bool,
        json!(true),
        "Launch the Agent Core when the app starts.",
    );
    // --- browser (Phase 4)
    register(
        "browser.enabled",
        T::Bool,
        json!(true),
        "Let agent tasks use the sandboxed headless browser.",
    );
    register(
        "browser.allowed_origins",
        ORIGIN_LIST,
        json!([]),
        "Origins pages may be opened from without asking (example.com, *.example.com, https://host:port).",
    );
    register(
        "browser.blocked_origins",
        ORIGIN_LIST,
        json!([]),
        "Origins that never load, as pages or as parts of pages. Private-network hosts are always blocked \
         unless allowed by name.",
    );
    register(
        "browser.memory_limit_mb",
        T::Int {
            min: 256,
            max: 8192,
        },
        json!(2048),
        "Memory limit for the browser (separate from the model memory budget).",
    );
    register(
        "browser.max_sessions",
        T::Int { min: 1, max: 8 },
        json!(3),
        "Browser sessions open at the same time.",
    );
    register(
        "browser.idle_close_seconds",
        T::Int {
            min: 60,
            max: 86_400,
        },
        json!(900),
        "Close a browser session nobody used for this long.",
    );
    register(
        "browser.downloads_enabled",
        T::Bool,
        json!(true),
        "Let pages of agent tasks download files into the isolated downloads folder (never opened \
         or run; only from origins the browser policy allows).",
    );
    register(
        "browser.download_timeout_seconds",
        T::Int {
            min: 10,
            max: 3_600,
        },
        json!(300),
        "Cancel a download that has not finished after this long.",
    );
    register(
        "browser.download_max_mb",
        T::Int { min: 1, max: 4_096 },
        json!(200),
        "Cancel a download larger than this.",
    );
    register(
        "browser.navigation_retries",
        T::Int { min: 0, max: 5 },
        json!(2),
        "Times a page that failed to open because of a network error or a timeout is opened again. \
         Only plain page opens are retried, never form submits, clicks or history steps.",
    );
    // --- native UI push channel (Phase 4)
    register(
        "ui.approval_disconnect_grace_seconds",
        T::Int { min: 0, max: 600 },
        json!(15),
        "Pending approvals are denied when no app window is connected to show them for this long.",
    );
    out
}

static REGISTRY: LazyLock<Vec<RegisteredSetting>> = LazyLock::new(registry);
static DEFINITIONS: LazyLock<Vec<SettingDefinition>> =
    LazyLock::new(|| REGISTRY.iter().map(|r| r.definition.clone()).collect());

/// Every registered setting, in registration order (Python `SETTING_DEFINITIONS`).
pub fn setting_definitions() -> &'static [SettingDefinition] {
    &DEFINITIONS
}

/// `SETTING_DEFINITIONS.get(key)`.
pub fn setting_definition(key: &str) -> Option<&'static SettingDefinition> {
    DEFINITIONS.iter().find(|d| d.key == key)
}

/// The validator of a registered key, or `None` for an unknown key.
pub fn setting_adapter(key: &str) -> Option<&'static SettingAdapter> {
    REGISTRY
        .iter()
        .find(|r| r.definition.key == key)
        .map(|r| &r.adapter)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(key: &str, value: JsonValue, strict: bool) -> Result<JsonValue, Vec<String>> {
        setting_adapter(key)
            .expect("registered")
            .validate(&value, strict)
    }

    #[test]
    fn registry_is_complete_and_defaults_are_valid() {
        let keys: Vec<&str> = setting_definitions()
            .iter()
            .map(|d| d.key.as_str())
            .collect();
        assert_eq!(keys.len(), 81);
        assert_eq!(keys[0], "ui.launch_at_login");
        assert_eq!(keys[keys.len() - 1], "ui.approval_disconnect_grace_seconds");
        for d in setting_definitions() {
            assert!(!looks_like_secret_key(&d.key), "{}", d.key);
            assert!(setting_adapter(&d.key)
                .unwrap()
                .validate(&d.default, true)
                .is_ok());
        }
        assert_eq!(
            setting_definition("inference.top_p").unwrap().default,
            json!(0.95)
        );
        assert!(setting_adapter("nope").is_none());
    }

    #[test]
    fn secret_keys_are_detected() {
        for key in [
            "ipc.token",
            "api_key",
            "x.password",
            "google.oauth.client",
            "a-b_key",
            "user.PIN",
            "x.tokens",
        ] {
            assert!(looks_like_secret_key(key), "{key}");
        }
        for key in [
            "inference.max_response_length",
            "ui.keyboard",
            "memory.retention_days",
            "tokenizer.path",
        ] {
            assert!(!looks_like_secret_key(key), "{key}");
        }
    }

    #[test]
    fn strict_validation_matches_pydantic() {
        // Expected messages were produced by Pydantic.
        assert_eq!(
            check("inference.temperature", json!(1), true),
            Ok(json!(1.0))
        );
        assert_eq!(
            check("inference.temperature", json!(true), true),
            Err(vec!["Input should be a valid number".into()])
        );
        assert_eq!(
            check("inference.temperature", json!(3), true),
            Err(vec!["Input should be less than or equal to 2".into()])
        );
        assert_eq!(
            check("inference.top_p", json!(0), true),
            Err(vec!["Input should be greater than 0".into()])
        );
        assert_eq!(
            check("inference.top_k", json!(1.0), true),
            Err(vec!["Input should be a valid integer".into()])
        );
        assert_eq!(
            check("inference.top_k", json!(true), true),
            Err(vec!["Input should be a valid integer".into()])
        );
        assert_eq!(
            check("inference.top_k", json!(-1), true),
            Err(vec!["Input should be greater than or equal to 0".into()])
        );
        assert_eq!(
            check("inference.top_k", json!(1001), true),
            Err(vec!["Input should be less than or equal to 1000".into()])
        );
        assert_eq!(
            check("ui.launch_at_login", json!(1), true),
            Err(vec!["Input should be a valid boolean".into()])
        );
        assert_eq!(
            check("model.default_id", json!(1), true),
            Err(vec!["Input should be a valid string".into()])
        );
        assert_eq!(
            check("ui.appearance", json!("x"), true),
            Err(vec!["Input should be 'system', 'light' or 'dark'".into()])
        );
        assert_eq!(
            check("ui.chat_hotkey", json!("x"), true),
            Err(vec![
                "Input should be 'option+space', 'control+option+space', 'command+shift+space' or 'off'".into()
            ])
        );
        assert_eq!(
            check("screen.excluded_apps", json!(["", ""]), true),
            Err(vec![
                "String should have at least 1 character".into(),
                "String should have at least 1 character".into()
            ])
        );
        assert_eq!(
            check("screen.excluded_apps", json!("abc"), true),
            Err(vec!["Input should be a valid list".into()])
        );
        assert_eq!(
            check("screen.excluded_apps", json!(["a".repeat(256)]), true),
            Err(vec!["String should have at most 255 characters".into()])
        );
        assert_eq!(
            check("screen.excluded_apps", json!(vec!["a"; 201]), true),
            Err(vec![
                "List should have at most 200 items after validation, not 201".into()
            ])
        );
        assert_eq!(
            check("screen.excluded_apps", json!([1]), true),
            Err(vec!["Input should be a valid string".into()])
        );
        assert_eq!(
            check("memory.context_token_budget", json!(u64::MAX), true),
            Err(vec!["Input should be less than or equal to 100000".into()])
        );
    }

    #[test]
    fn lax_validation_matches_pydantic() {
        assert_eq!(check("inference.top_k", json!(true), false), Ok(json!(1)));
        assert_eq!(
            check("inference.top_k", json!(1.5), false),
            Err(vec![
                "Input should be a valid integer, got a number with a fractional part".into()
            ])
        );
        assert_eq!(check("inference.top_k", json!(2.0), false), Ok(json!(2)));
        assert_eq!(check("inference.top_k", json!("7"), false), Ok(json!(7)));
        assert_eq!(check("inference.top_k", json!(" 7 "), false), Ok(json!(7)));
        assert_eq!(check("inference.top_k", json!("7.0"), false), Ok(json!(7)));
        assert_eq!(
            check("inference.top_k", json!("1e3"), false),
            Err(vec![
                "Input should be a valid integer, unable to parse string as an integer".into()
            ])
        );
        assert_eq!(
            check("inference.top_k", JsonValue::Null, false),
            Err(vec!["Input should be a valid integer".into()])
        );
        assert_eq!(
            check("inference.temperature", json!(true), false),
            Ok(json!(1.0))
        );
        assert_eq!(
            check("inference.temperature", json!(" 0.5"), false),
            Ok(json!(0.5))
        );
        assert_eq!(
            check("inference.temperature", json!("nan"), false),
            Err(vec!["Input should be less than or equal to 2".into()])
        );
        for (value, expected) in [
            (json!(0), Ok(false)),
            (json!(1), Ok(true)),
            (json!("yes"), Ok(true)),
            (json!("off"), Ok(false)),
            (json!("TRUE"), Ok(true)),
            (json!(1.0), Ok(true)),
            (json!(2), Err(())),
            (json!("True "), Err(())),
        ] {
            let got = check("ui.launch_at_login", value.clone(), false);
            match expected {
                Ok(b) => assert_eq!(got, Ok(json!(b)), "{value}"),
                Err(()) => assert_eq!(
                    got,
                    Err(vec![
                        "Input should be a valid boolean, unable to interpret input".into()
                    ]),
                    "{value}"
                ),
            }
        }
        assert_eq!(
            check("ui.appearance", json!("Dark"), false),
            Err(vec!["Input should be 'system', 'light' or 'dark'".into()])
        );
    }

    #[test]
    fn origin_lists_are_validated() {
        assert_eq!(
            check(
                "browser.allowed_origins",
                json!(["example.com", "*.x.org"]),
                true
            ),
            Ok(json!(["example.com", "*.x.org"]))
        );
        assert_eq!(
            check(
                "browser.allowed_origins",
                json!(["ftp://x", "file:///", ""]),
                true
            ),
            Err(vec![
                "Value error, only http and https origins can be listed (got 'ftp')".into(),
                "Value error, only http and https origins can be listed (got 'file')".into(),
                "String should have at least 1 character".into(),
            ])
        );
        assert_eq!(
            check("browser.allowed_origins", json!([" "]), true),
            Err(vec!["Value error, empty origin pattern".into()])
        );
        assert!(check("browser.memory_limit_mb", json!(100), true).is_err());
    }
}
