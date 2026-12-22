//! Hybrid model routing: which model answers a request, and what may leave the Mac.
//!
//! Three targets: a free-tier cloud model (the default while online, so the Mac holds no large
//! model), a tiny local model that classifies requests and writes chat titles, and a large local
//! model loaded only while a request needs it.
//!
//! **Private is the default.** [`RouteHint::default`] keeps a request on this Mac; a caller has to
//! say [`RouteHint::public`] for the cloud to be considered at all, so code that forgets to decide
//! never sends anything out.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::base::Timestamp;
use crate::components::accounts::Secret;
use crate::components::llm::LanguageModel;
use crate::components::model_runtime::{ChatMessage, ChunkStream, ModelStatus, SamplingOverrides};
use crate::errors::{LaiError, LaiResult};

/// Memory the tiny model itself (weights and KV cache) may take: 1.2 GB. The engine process that
/// runs it is counted on top of that in the governor's reservation.
pub const ROUTER_MODEL_MAX_BYTES: i64 = 1_200_000_000;
/// The tiny model's engine process is stopped when its measured footprint passes this.
pub const ROUTER_PROCESS_MAX_BYTES: i64 = 2 * 1024 * 1024 * 1024;

crate::str_enum! {
    pub enum RoutingMode {
        /// Cloud by default; simple requests may be answered by the tiny local model.
        Hybrid = "hybrid",
        /// Every public request goes to the cloud first.
        CloudFirst = "cloud_first",
        /// Nothing is ever sent to a cloud model.
        LocalOnly = "local_only",
    }
}

crate::str_enum! {
    pub enum Complexity {
        /// Small talk or a one-step question: no tools, a short answer.
        Simple = "simple",
        /// May need tools or several steps.
        AgentTool = "agent_tool",
        /// Long code or reasoning work.
        HeavyCoding = "heavy_coding",
    }
}

crate::str_enum! {
    pub enum RequestSensitivity {
        Public = "public",
        /// Stays on this Mac.
        Private = "private",
    }
}

crate::str_enum! {
    pub enum RouteTier {
        TinyLocal = "tiny_local",
        CloudFree = "cloud_free",
        HeavyLocal = "heavy_local",
    }
}

crate::str_enum! {
    /// Where a [`RouteDecision`] came from.
    pub enum DecisionSource {
        /// The fixed rules in code (always applied, and the only judge of what is forced private).
        Rules = "rules",
        /// The tiny local model, on top of the rules.
        RouterModel = "router_model",
        /// The conversation or task is marked local-only.
        LocalOnly = "local_only",
    }
}

/// How one incoming request is routed. `complexity`, `sensitivity` and `target` are the JSON object
/// the tiny model answers with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteDecision {
    pub complexity: Complexity,
    pub sensitivity: RequestSensitivity,
    pub target: RouteTier,
    pub source: DecisionSource,
    /// Why, for the status and the log. Never holds any of the request's text.
    pub reason: String,
}

impl RouteDecision {
    pub fn is_private(&self) -> bool {
        self.sensitivity == RequestSensitivity::Private
    }

    pub fn private(source: DecisionSource, reason: impl Into<String>) -> Self {
        Self {
            complexity: Complexity::AgentTool,
            sensitivity: RequestSensitivity::Private,
            target: RouteTier::HeavyLocal,
            source,
            reason: reason.into(),
        }
    }

    pub fn hint(&self) -> RouteHint {
        RouteHint {
            sensitivity: self.sensitivity,
            target: self.target,
        }
    }
}

/// What a model call is allowed to do, passed with every generation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RouteHint {
    pub sensitivity: RequestSensitivity,
    pub target: RouteTier,
}

impl Default for RouteHint {
    /// Private, on the local worker model.
    fn default() -> Self {
        Self {
            sensitivity: RequestSensitivity::Private,
            target: RouteTier::HeavyLocal,
        }
    }
}

impl RouteHint {
    /// The content may be sent to the cloud model.
    pub fn public() -> Self {
        Self {
            sensitivity: RequestSensitivity::Public,
            target: RouteTier::CloudFree,
        }
    }

    pub fn is_private(&self) -> bool {
        self.sensitivity == RequestSensitivity::Private
    }

    /// The same request without the tiny model (work it cannot do: plans, tool choices).
    pub fn without_tiny(mut self) -> Self {
        if self.target == RouteTier::TinyLocal {
            self.target = if self.is_private() {
                RouteTier::HeavyLocal
            } else {
                RouteTier::CloudFree
            };
        }
        self
    }
}

/// The model that answered (reported with a reply and in the status).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteTaken {
    pub tier: RouteTier,
    pub model_id: String,
    /// The cloud was tried first and a local model took over.
    pub fell_back: bool,
    /// Why this model (e.g. `cloud`, `private`, `rate_limited`, `offline`, `local_only_mode`).
    pub reason: String,
}

crate::str_enum! {
    /// Why a cloud call did not work. `as_str` is the `cloud_failure` detail of the error.
    pub enum CloudFailure {
        Offline = "offline",
        Timeout = "timeout",
        RateLimited = "rate_limited",
        /// HTTP 413, or more tokens than the plan allows in one request.
        TooLarge = "too_large",
        Server = "server_error",
        /// The key is missing, wrong or not allowed.
        Auth = "auth",
        /// The provider refused the request (unknown model, unsupported option).
        Rejected = "rejected",
        /// The answer could not be read, or the stream broke off.
        BadResponse = "bad_response",
    }
}

impl CloudFailure {
    /// The error callers see. `what` holds no request or response text, address or key.
    pub fn error(self, status: Option<u16>) -> LaiError {
        let message = match self {
            CloudFailure::Offline => "the cloud model could not be reached",
            CloudFailure::Timeout => "the cloud model did not answer in time",
            CloudFailure::RateLimited => "the cloud model's free limit is used up for now",
            CloudFailure::TooLarge => "the request is too large for the cloud model's plan",
            CloudFailure::Server => "the cloud provider has a problem",
            CloudFailure::Auth => "the cloud provider refused the API key",
            CloudFailure::Rejected => "the cloud provider refused the request",
            CloudFailure::BadResponse => "the cloud model's answer broke off",
        };
        let err = match self {
            CloudFailure::Timeout => LaiError::timeout(message),
            CloudFailure::RateLimited | CloudFailure::TooLarge => {
                LaiError::resource_exhausted(message)
            }
            CloudFailure::Auth => LaiError::permission_denied(message),
            _ => LaiError::model(message),
        }
        .detail("cloud_failure", self.as_str());
        match status {
            Some(status) => err.detail("status", status),
            None => err,
        }
    }

    /// The failure an error made by [`CloudFailure::error`] stands for.
    pub fn of(err: &LaiError) -> Option<Self> {
        err.details
            .get("cloud_failure")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
    }
}

/// Seconds the provider asked to wait (`retry-after`), carried in the error's details.
pub const RETRY_AFTER_DETAIL: &str = "retry_after_seconds";

crate::str_enum! {
    pub enum CloudState {
        Ready = "ready",
        /// `routing.mode` is `local_only`.
        Off = "off",
        /// No key saved, or no address or model for a custom provider.
        NotConfigured = "not_configured",
        /// The last call failed; requests go to the local model until `retry_at`.
        CoolingDown = "cooling_down",
    }
}

/// A cloud provider this app knows. Addresses and models as in the providers' own documentation
/// on 2026-12-22; free offers change, so the model is a setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudPreset {
    pub id: &'static str,
    pub base_url: &'static str,
    /// Used while `routing.cloud_model` is empty.
    pub model: &'static str,
    /// Most tokens (prompt and answer) worth sending at once on the free plan.
    pub context_length: i64,
}

pub const CUSTOM_PROVIDER: &str = "custom";

pub const CLOUD_PRESETS: &[CloudPreset] = &[
    CloudPreset {
        id: "groq",
        base_url: "https://api.groq.com/openai/v1",
        model: "openai/gpt-oss-120b",
        // The free plan allows 8,000 tokens a minute, prompt and answer together.
        context_length: 8_000,
    },
    CloudPreset {
        id: "openrouter",
        base_url: "https://openrouter.ai/api/v1",
        // OpenRouter's own router over its models that are free at the moment.
        model: "openrouter/free",
        context_length: 32_000,
    },
    CloudPreset {
        id: "gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        model: "gemini-3.8-flash",
        context_length: 128_000,
    },
    CloudPreset {
        id: CUSTOM_PROVIDER,
        base_url: "",
        model: "",
        context_length: 32_000,
    },
];

pub fn cloud_preset(id: &str) -> Option<&'static CloudPreset> {
    CLOUD_PRESETS.iter().find(|p| p.id == id)
}

/// A place an OpenAI-compatible chat API answers at.
#[derive(Clone)]
pub struct CloudEndpoint {
    /// Preset id (`groq`, `openrouter`, `gemini`, `custom`).
    pub provider: String,
    pub base_url: String,
    pub model: String,
    /// `None` only for a custom server on this Mac.
    pub key: Option<Secret>,
    /// Most tokens (prompt and answer) worth sending in one request.
    pub context_length: i64,
}

/// Where the cloud backend gets its endpoint, read for every request (settings and Keychain).
#[async_trait]
pub trait CloudEndpointSource: Send + Sync {
    async fn endpoint(&self) -> LaiResult<Option<CloudEndpoint>>;
    /// Model id and context length, without reading the Keychain.
    fn describe(&self) -> (String, i64);
}

/// A cloud model: the ordinary [`LanguageModel`] plus streaming.
///
/// Implementations send what they are given. Whether something may be sent is decided before, by
/// the router; nothing else in the app holds a `CloudModel`.
#[async_trait]
pub trait CloudModel: LanguageModel {
    /// Whether a call can be made at all (a key or address is set).
    async fn configured(&self) -> bool;
    async fn stream(
        &self,
        messages: Vec<ChatMessage>,
        overrides: SamplingOverrides,
        json_schema: Option<String>,
    ) -> LaiResult<ChunkStream>;
}

/// Decides how a request is routed (the router; `None`-like fakes keep everything local).
#[async_trait]
pub trait RequestRouter: Send + Sync {
    /// `local_only`: the user, the conversation or the task says the request stays on this Mac.
    async fn decide(&self, text: &str, local_only: bool) -> RouteDecision;
    /// Keep an on-demand local model loaded between the calls of one piece of work.
    fn work(&self) -> WorkHold;
}

/// Something that ends when it is dropped.
pub type HoldGuard = Box<dyn Send + Sync>;
type HoldSource = Arc<dyn Fn() -> HoldGuard + Send + Sync>;

/// Keeps an on-demand local model loaded while a piece of work (a chat turn, an agent task) goes
/// on, so its calls share one load. Holding does not load anything. While the work waits for the
/// user it is paused, so no large model sits in memory during an approval.
#[derive(Clone)]
pub struct WorkHold {
    source: Option<HoldSource>,
    held: Arc<std::sync::Mutex<Option<HoldGuard>>>,
}

impl WorkHold {
    pub fn new(source: HoldSource) -> Self {
        let held = Arc::new(std::sync::Mutex::new(Some(source())));
        Self {
            source: Some(source),
            held,
        }
    }

    /// Holds nothing (tests, or no router).
    pub fn none() -> Self {
        Self {
            source: None,
            held: Arc::default(),
        }
    }

    pub fn pause(&self) {
        let guard = self.held.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(guard);
    }

    pub fn resume(&self) {
        if let Some(source) = &self.source {
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if held.is_none() {
                *held = Some(source());
            }
        }
    }
}

/// `routing.status`: what answers now, and what is in memory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingStatus {
    pub mode: RoutingMode,
    /// The model answering now, or the last one that did. `None` before the first request.
    pub route: Option<RouteTaken>,
    /// A generation is running on `route`.
    pub active: bool,
    pub cloud: CloudStatus,
    /// The tiny model's slot.
    pub router: ModelStatus,
    /// The large local model's slot (also what `model.get_status` reports).
    pub worker: ModelStatus,
    /// The configured tiny model (`null`: none, the rules alone classify and chats get no titles).
    pub router_model_id: Option<String>,
    /// The local model loaded on demand (`null`: none, private requests cannot be answered).
    pub worker_model_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudStatus {
    pub state: CloudState,
    pub provider: String,
    pub base_url: String,
    pub model_id: String,
    /// A key for this provider is in the Keychain. Never the key itself.
    pub key_saved: bool,
    pub last_failure: Option<CloudFailure>,
    pub retry_at: Option<Timestamp>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_says_nothing_stays_on_the_mac() {
        assert!(RouteHint::default().is_private());
        assert!(crate::components::llm::CompleteOptions::default()
            .route
            .is_private());
        assert!(!RouteHint::public().is_private());
    }

    #[test]
    fn private_work_never_moves_to_the_cloud_when_the_tiny_model_is_left_out() {
        let tiny = |sensitivity| RouteHint {
            sensitivity,
            target: RouteTier::TinyLocal,
        };
        assert_eq!(
            tiny(RequestSensitivity::Private).without_tiny().target,
            RouteTier::HeavyLocal
        );
        assert_eq!(
            tiny(RequestSensitivity::Public).without_tiny().target,
            RouteTier::CloudFree
        );
    }

    #[test]
    fn failures_survive_the_trip_through_an_error() {
        for failure in CloudFailure::ALL {
            let err = failure.error(Some(500));
            assert_eq!(CloudFailure::of(&err), Some(*failure));
        }
        assert_eq!(CloudFailure::of(&LaiError::internal("x")), None);
    }

    #[test]
    fn a_hold_ends_while_paused_and_when_dropped() {
        use std::sync::atomic::{AtomicI64, Ordering};
        struct Count(Arc<AtomicI64>);
        impl Drop for Count {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let n = Arc::new(AtomicI64::new(0));
        let m = n.clone();
        let hold = WorkHold::new(Arc::new(move || {
            m.fetch_add(1, Ordering::SeqCst);
            Box::new(Count(m.clone()))
        }));
        assert_eq!(n.load(Ordering::SeqCst), 1);
        hold.pause();
        assert_eq!(n.load(Ordering::SeqCst), 0);
        hold.resume();
        hold.resume();
        assert_eq!(n.load(Ordering::SeqCst), 1);
        let copy = hold.clone();
        drop(hold);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        drop(copy);
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }
}
