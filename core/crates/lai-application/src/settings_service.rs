//! Validated runtime settings with an in-memory view for synchronous readers (budget, params).

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::json;

use lai_contracts::components::model_runtime::{
    EngineOptions, InferenceParams, LlamaCppOptions, MlxOptions,
};
use lai_contracts::errors::{json_list, LaiError, LaiResult};
use lai_contracts::ipc_payloads::SettingDescription;
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::settings::{setting_adapter, setting_definitions};
use lai_contracts::storage::SettingsStore;
use lai_contracts::{JsonMap, JsonValue};

use crate::util::truthy;

pub type ReservedSource = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Called after `update` stored new values, with the keys that were written.
pub type SettingsListener = Arc<dyn Fn(&[String]) + Send + Sync>;

pub struct SettingsService {
    store: Arc<dyn SettingsStore>,
    config_budget: i64,
    values: RwLock<JsonMap>,
    reserved_bytes: RwLock<Option<ReservedSource>>,
    listeners: RwLock<Vec<SettingsListener>>,
}

fn defaults() -> JsonMap {
    setting_definitions()
        .iter()
        .map(|d| (d.key.clone(), d.default.clone()))
        .collect()
}

fn params_from(values: &JsonMap) -> InferenceParams {
    let f = |k: &str| {
        values
            .get(k)
            .and_then(JsonValue::as_f64)
            .unwrap_or_default()
    };
    let i = |k: &str| {
        values
            .get(k)
            .and_then(JsonValue::as_i64)
            .unwrap_or_default()
    };
    InferenceParams {
        temperature: f("inference.temperature"),
        top_p: f("inference.top_p"),
        top_k: i("inference.top_k"),
        context_length: i("inference.context_length"),
        max_tokens: i("inference.max_response_length"),
    }
}

fn engine_options_from(values: &JsonMap) -> EngineOptions {
    let defaults = EngineOptions::default();
    let f = |k: &str, d: f64| values.get(k).and_then(JsonValue::as_f64).unwrap_or(d);
    let i = |k: &str, d: i64| values.get(k).and_then(JsonValue::as_i64).unwrap_or(d);
    let b = |k: &str, d: bool| values.get(k).and_then(JsonValue::as_bool).unwrap_or(d);
    let (l, m) = (&defaults.llama_cpp, &defaults.mlx);
    EngineOptions {
        llama_cpp: LlamaCppOptions {
            gpu_layers: i("inference.llama_cpp.gpu_layers", l.gpu_layers),
            batch_size: i("inference.llama_cpp.batch_size", l.batch_size),
            threads: i("inference.llama_cpp.threads", l.threads),
            flash_attention: b("inference.llama_cpp.flash_attention", l.flash_attention),
            use_mmap: b("inference.llama_cpp.use_mmap", l.use_mmap),
            min_p: f("inference.llama_cpp.min_p", l.min_p),
            repeat_penalty: f("inference.llama_cpp.repeat_penalty", l.repeat_penalty),
            seed: i("inference.llama_cpp.seed", l.seed),
        },
        mlx: MlxOptions {
            cache_limit_mb: i("inference.mlx.cache_limit_mb", m.cache_limit_mb),
            min_p: f("inference.mlx.min_p", m.min_p),
            repetition_penalty: f("inference.mlx.repetition_penalty", m.repetition_penalty),
            seed: i("inference.mlx.seed", m.seed),
        },
    }
}

impl SettingsService {
    pub fn new(store: Arc<dyn SettingsStore>, config_budget_bytes: i64) -> Self {
        Self {
            store,
            config_budget: config_budget_bytes,
            values: RwLock::new(defaults()),
            reserved_bytes: RwLock::new(None),
            listeners: RwLock::new(Vec::new()),
        }
    }

    pub fn set_reserved_source(&self, reserved: ReservedSource) {
        *self
            .reserved_bytes
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(reserved);
    }

    /// Run `listener` after every successful `update` (the Screen Engine reacts to its switch).
    pub fn add_listener(&self, listener: SettingsListener) {
        self.listeners
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    // ------------------------------------------------------------------ reads

    pub fn value(&self, key: &str) -> LaiResult<JsonValue> {
        self.values
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .ok_or_else(|| LaiError::not_found("unknown setting key").detail("key", key))
    }

    /// `value(key)` for readers that know the key is registered (`Null` otherwise).
    pub fn get(&self, key: &str) -> JsonValue {
        self.value(key).unwrap_or(JsonValue::Null)
    }

    pub fn snapshot(&self, keys: Option<&[String]>) -> LaiResult<JsonMap> {
        let values = self.values.read().unwrap_or_else(|e| e.into_inner());
        let Some(keys) = keys else {
            return Ok(values.clone());
        };
        let unknown: Vec<&String> = keys.iter().filter(|k| !values.contains_key(*k)).collect();
        if !unknown.is_empty() {
            return Err(LaiError::not_found("unknown setting key").detail("keys", json!(unknown)));
        }
        Ok(keys
            .iter()
            .map(|k| (k.clone(), values[k.as_str()].clone()))
            .collect())
    }

    pub fn definitions(keys: Option<&[String]>) -> Vec<SettingDescription> {
        setting_definitions()
            .iter()
            .filter(|d| keys.map_or(true, |keys| keys.contains(&d.key)))
            .map(|d| SettingDescription {
                key: d.key.clone(),
                description: d.description.clone(),
                default: d.default.clone(),
            })
            .collect()
    }

    pub fn model_budget_bytes(&self) -> i64 {
        let configured = self
            .get("resources.model_memory_budget_bytes")
            .as_i64()
            .unwrap_or(i64::MAX);
        self.config_budget.min(configured)
    }

    pub fn inference_params(&self) -> InferenceParams {
        params_from(&self.values.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub async fn inference_params_async(&self) -> InferenceParams {
        self.inference_params()
    }

    /// Engine-specific options (`inference.llama_cpp.*`, `inference.mlx.*`) for the next load.
    pub fn engine_options(&self) -> EngineOptions {
        engine_options_from(&self.values.read().expect("settings lock"))
    }

    pub fn startup_model(&self) -> Option<String> {
        if !truthy(&self.get("model.load_on_startup")) {
            return None;
        }
        self.get("model.default_id")
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    }

    // ------------------------------------------------------------------ writes

    pub async fn update(&self, values: JsonMap, actor: &str) -> LaiResult<JsonMap> {
        let mut validated = JsonMap::new();
        for (key, raw) in values {
            let Some(adapter) = setting_adapter(&key) else {
                return Err(LaiError::not_found("unknown setting key").detail("key", key));
            };
            match adapter.validate(&raw, true) {
                Ok(value) => {
                    validated.insert(key, value);
                }
                Err(errors) => {
                    return Err(LaiError::protocol("invalid value for setting")
                        .detail("key", key)
                        .detail("errors", json_list(errors)));
                }
            }
        }
        // Every send or change in a linked account needs a fresh, confirmed approval (Phase 6):
        // this switch documents that and cannot be turned off.
        if validated.get("accounts.require_send_approval") == Some(&JsonValue::Bool(false)) {
            return Err(LaiError::security_policy(
                "sending mail and changing calendars always asks first; this cannot be turned off",
            )
            .detail("key", "accounts.require_send_approval"));
        }
        let mut merged = self
            .values
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for (key, value) in &validated {
            merged.insert(key.clone(), value.clone());
        }
        if let Err(exc) = params_from(&merged).validate() {
            return Err(LaiError::protocol("inconsistent inference settings")
                .detail("errors", json!([exc.message])));
        }
        let new_budget = merged
            .get("resources.model_memory_budget_bytes")
            .and_then(JsonValue::as_i64)
            .unwrap_or(i64::MAX);
        let reserved = self
            .reserved_bytes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(reserved) = reserved {
            let reserved_now = reserved();
            if new_budget < reserved_now {
                return Err(LaiError::conflict(
                    "the loaded model needs more than the new budget; unload it first",
                )
                .detail("budget_bytes", new_budget)
                .detail("reserved_bytes", reserved()));
            }
        }
        let keys: Vec<String> = validated.keys().cloned().collect();
        for (key, value) in validated {
            self.store.set(&key, value.clone(), actor).await?;
            self.values
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, value);
        }
        let listeners = self
            .listeners
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(&keys);
        }
        Ok(self
            .values
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }
}

#[async_trait]
impl Component for SettingsService {
    fn name(&self) -> &str {
        "settings"
    }

    async fn start(&self) -> LaiResult<()> {
        let mut all = self.store.all().await?;
        if all.contains_key("accounts.require_send_approval") {
            // Always on (see `update`), whatever an older version stored.
            all.insert(
                "accounts.require_send_approval".into(),
                JsonValue::Bool(true),
            );
        }
        *self.values.write().unwrap_or_else(|e| e.into_inner()) = all;
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        let n = self.values.read().unwrap_or_else(|e| e.into_inner()).len();
        HealthCheck::ok_with(format!("{n} settings"))
    }
}
