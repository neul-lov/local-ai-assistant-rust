//! Centralized tool registry: the agent's only way to act.
//!
//! * Explicit allowlist: only tools registered here exist; a task may use only the subset it was
//!   started with. There is no shell, code execution, file-system or network tool.
//! * Arguments are validated by strict argument models (no coercion, no unknown keys, bounded
//!   sizes) independently of what the model claims; results are typed.
//! * Every call has a timeout and returns a typed outcome with an error code; nothing raises into
//!   the agent loop (only a failure of the approval machinery itself is returned as `Err`).
//! * Tools cannot call tools (a call made while another tool runs is `CHAIN_BLOCKED`), and per-task
//!   call caps apply.
//! * Once a task has seen untrusted content, tools with side effects need the user's approval.
//! * Irreversible tools always need the user's approval, for that one call only (`confirm` tier):
//!   no earlier grant covers them and the decision must be confirmed explicitly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use lai_application::content_safety::neutralize;
use lai_application::memory_manager::MemoryManager;
use lai_application::permissions::PermissionService;
use lai_application::privacy::PRIVATE_TOOLS;
use lai_contracts::base::Timestamp;
use lai_contracts::browser_policy::py_repr;
use lai_contracts::components::agent_core::{ToolErrorCode, ToolInfo, ToolOutcome};
use lai_contracts::components::memory::{
    ArchiveKind, MemoryKind, MemoryProposal, MemoryQuery, MemoryRecord, MemoryStatus,
    NewArchiveEvent, Principal, SourceRef, Trust, WriteOutcome,
};
use lai_contracts::components::permissions::{Capability, PermissionRequest};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::{json_map, JsonMap, JsonValue};

use crate::args::{summarize, EXTRA_INPUT};
pub use crate::args::{ArgError, ArgsModel};
use crate::util::{describe_error, elapsed_ms, panic_message, py_dumps, to_json, truncate_chars};

tokio::task_local! {
    /// The tool running in this task (Python `_ACTIVE_TOOL` context variable).
    static ACTIVE_TOOL: String;
}

fn active_tool() -> bool {
    ACTIVE_TOOL.try_with(|_| ()).is_ok()
}

/// A deliberate tool failure with its error code (Python `ToolFailure`).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolFailure {
    pub code: ToolErrorCode,
    pub message: String,
}

impl ToolFailure {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Why a tool handler or preflight did not produce a result: a deliberate [`ToolFailure`], or any
/// other error (reported as `TOOL_FAILED` with the error's class name, like an uncaught Python
/// exception).
#[derive(Clone, Debug, PartialEq)]
pub enum ToolError {
    Failure(ToolFailure),
    Error(LaiError),
}

impl From<ToolFailure> for ToolError {
    fn from(value: ToolFailure) -> Self {
        ToolError::Failure(value)
    }
}

impl From<LaiError> for ToolError {
    fn from(value: LaiError) -> Self {
        ToolError::Error(value)
    }
}

/// Called with `true` while waiting for the user's approval, `false` after.
pub type WaitingCallback = Arc<dyn Fn(bool) -> BoxFuture<'static, LaiResult<()>> + Send + Sync>;

#[derive(Clone)]
pub struct ToolContext {
    pub task_id: Uuid,
    pub principal: Principal,
    pub allowed: HashSet<String>,
    pub requester: String,
    pub request_id: Option<Uuid>,
    pub tainted: bool,
    /// The task stays on this Mac. A tool that sends the model's words elsewhere asks first.
    pub local_only: bool,
    /// Called with true while waiting for the user's approval, false after.
    pub on_waiting: Option<WaitingCallback>,
    pub calls: HashMap<String, i64>,
    /// The task's goal (the user's words), shown with approval requests.
    pub goal: String,
    /// Set for the duration of one call: the `grant` of the approval its preflight asked for.
    pub approved: Option<String>,
    /// Set for the duration of one call: when the registry stops waiting for the handler. A
    /// handler that starts something outside the core (a Shortcut) bounds it by this, so it never
    /// keeps running after the call was reported as timed out.
    pub deadline: Option<Instant>,
    /// Set by a handler whose result holds something from a local-only conversation.
    private: Arc<AtomicBool>,
}

impl ToolContext {
    /// This call's result must stay on this Mac.
    pub fn mark_private(&self) {
        self.private.store(true, Ordering::SeqCst);
    }

    /// Whether any call of the task was marked by [`ToolContext::mark_private`].
    pub fn found_private(&self) -> bool {
        self.private.load(Ordering::SeqCst)
    }

    pub fn new(
        task_id: Uuid,
        principal: Principal,
        allowed: impl IntoIterator<Item = String>,
        requester: impl Into<String>,
    ) -> Self {
        Self {
            task_id,
            principal,
            allowed: allowed.into_iter().collect(),
            requester: requester.into(),
            request_id: None,
            tainted: false,
            local_only: false,
            on_waiting: None,
            calls: HashMap::new(),
            goal: String::new(),
            approved: None,
            deadline: None,
            private: Arc::default(),
        }
    }
}

/// Longest approval preview carried over IPC. It holds a full schema-allowed `gmail_send` body
/// (20,000 characters) or `calendar_create_event` description (4,000 characters) with its header,
/// so a confirmed write is shown in full.
pub const MAX_PREVIEW_CHARS: usize = 24_000;

/// What a tool's `preflight` found needs the user's approval before the call may run.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalNeed {
    pub capability: Capability,
    pub resource: String,
    pub purpose: String,
    pub preview: String,
    /// One-time, explicitly confirmed approval (no grant covers it).
    pub confirm: bool,
    /// Handed to the handler in `ToolContext::approved` when the user allows it.
    pub grant: String,
}

/// A handler's success: the result model's dump and whether it carries untrusted content.
pub type ToolReturn = (JsonValue, bool);
pub type ToolHandler = Arc<
    dyn Fn(JsonMap, ToolContext) -> BoxFuture<'static, Result<ToolReturn, ToolError>> + Send + Sync,
>;
pub type ToolPreflight = Arc<
    dyn Fn(JsonMap, ToolContext) -> BoxFuture<'static, Result<Option<ApprovalNeed>, ToolError>>
        + Send
        + Sync,
>;

fn parse_args<A: DeserializeOwned>(args: JsonMap) -> Result<A, ToolError> {
    serde_json::from_value(JsonValue::Object(args)).map_err(|e| {
        ToolError::Failure(ToolFailure::new(
            ToolErrorCode::InvalidArguments,
            e.to_string(),
        ))
    })
}

#[derive(Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub args_model: ArgsModel,
    pub handler: ToolHandler,
    pub side_effect: bool,
    /// Cannot be undone: every call needs a one-time, explicitly confirmed approval.
    pub irreversible: bool,
    pub timeout_seconds: f64,
    pub max_calls_per_task: i64,
    /// Capability named in approval requests for this tool.
    pub capability: Capability,
    /// Inspects the live state before the call (bounded by the tool timeout, never waiting on the
    /// user) and says what needs approval; the approval wait itself is not part of the timeout.
    pub preflight: Option<ToolPreflight>,
    /// The result goes to the model in memory only: the agent stores a placeholder in its steps
    /// and the archive instead of the result's `text` (screen text is never written to disk).
    pub memory_only: bool,
    /// Shows the screen or works in one of the user's accounts: a task that calls it stays on
    /// this Mac from then on (its later model calls never go to a cloud model).
    pub private: bool,
}

impl ToolSpec {
    /// A tool whose handler takes the validated arguments as `A` and returns a result model `R`
    /// and whether it is untrusted. Defaults as in Python: no side effect, 10 s, 20 calls per
    /// task, capability `memory.write`, no preflight.
    pub fn new<A, R, F, Fut>(
        name: &str,
        description: &str,
        args_model: ArgsModel,
        handler: F,
    ) -> Self
    where
        A: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(R, bool), ToolError>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let handler: ToolHandler = Arc::new(move |args: JsonMap, ctx: ToolContext| {
            let handler = handler.clone();
            Box::pin(async move {
                let args: A = parse_args(args)?;
                let (result, untrusted) = handler(args, ctx).await?;
                Ok((to_json(&result), untrusted))
            })
        });
        Self {
            name: name.to_string(),
            description: description.to_string(),
            args_model,
            handler,
            side_effect: false,
            irreversible: false,
            timeout_seconds: 10.0,
            max_calls_per_task: 20,
            capability: Capability::MemoryWrite,
            preflight: None,
            memory_only: false,
            private: PRIVATE_TOOLS.contains(&name),
        }
    }

    pub fn with_preflight<A, F, Fut>(mut self, preflight: F) -> Self
    where
        A: DeserializeOwned + Send + 'static,
        F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<ApprovalNeed>, ToolError>> + Send + 'static,
    {
        let preflight = Arc::new(preflight);
        self.preflight = Some(Arc::new(move |args: JsonMap, ctx: ToolContext| {
            let preflight = preflight.clone();
            Box::pin(async move {
                let args: A = parse_args(args)?;
                preflight(args, ctx).await
            })
        }));
        self
    }

    pub fn side_effect(mut self, value: bool) -> Self {
        self.side_effect = value;
        self
    }

    pub fn memory_only(mut self, value: bool) -> Self {
        self.memory_only = value;
        self
    }

    pub fn irreversible(mut self, value: bool) -> Self {
        self.irreversible = value;
        self
    }

    pub fn timeout_seconds(mut self, value: f64) -> Self {
        self.timeout_seconds = value;
        self
    }

    pub fn max_calls_per_task(mut self, value: i64) -> Self {
        self.max_calls_per_task = value;
        self
    }

    pub fn capability(mut self, value: Capability) -> Self {
        self.capability = value;
        self
    }

    pub fn info(&self) -> ToolInfo {
        ToolInfo {
            name: self.name.clone(),
            description: self.description.clone(),
            side_effect: self.side_effect || self.irreversible,
            irreversible: self.irreversible,
            timeout_seconds: self.timeout_seconds,
            arguments_schema: self.args_model.json_schema().clone(),
        }
    }
}

pub type TimeoutCap = Arc<dyn Fn() -> f64 + Send + Sync>;

pub struct ToolRegistry {
    tools: Mutex<BTreeMap<String, Arc<ToolSpec>>>,
    permissions: Option<Arc<PermissionService>>,
    timeout_cap: TimeoutCap,
}

/// Python `f"{x:g}"`.
pub(crate) fn fmt_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let sci = format!("{value:.5e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if (-4..6).contains(&exp) {
        let decimals = (5 - exp).max(0) as usize;
        trim(&format!("{value:.decimals$}"))
    } else {
        let sign = if exp < 0 { "-" } else { "+" };
        format!("{}e{sign}{:02}", trim(mantissa), exp.abs())
    }
}

impl ToolRegistry {
    pub fn new(permissions: Option<Arc<PermissionService>>) -> Self {
        Self::with_timeout_cap(permissions, Arc::new(|| 30.0))
    }

    pub fn with_timeout_cap(
        permissions: Option<Arc<PermissionService>>,
        timeout_cap: TimeoutCap,
    ) -> Self {
        Self {
            tools: Mutex::new(BTreeMap::new()),
            permissions,
            timeout_cap,
        }
    }

    /// Python raises `ValueError`; here a validation error.
    pub fn register(&self, spec: ToolSpec) -> LaiResult<()> {
        let mut tools = self.tools.lock().unwrap_or_else(|e| e.into_inner());
        if tools.contains_key(&spec.name) {
            return Err(LaiError::validation(format!(
                "tool {} is already registered",
                spec.name
            )));
        }
        let bare: String = spec.name.chars().filter(|c| *c != '_').collect();
        if bare.is_empty() || !bare.chars().all(char::is_alphanumeric) {
            return Err(LaiError::validation("tool names are lowercase identifiers"));
        }
        tools.insert(spec.name.clone(), Arc::new(spec));
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn infos(&self, names: Option<&HashSet<String>>) -> Vec<ToolInfo> {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|s| names.map_or(true, |n| n.contains(&s.name)))
            .map(|s| s.info())
            .collect()
    }

    pub fn side_effect(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|s| s.side_effect)
    }

    /// Whether `name`'s results stay in memory only (see [`ToolSpec::memory_only`]).
    pub fn memory_only(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|s| s.memory_only)
    }

    /// Whether using `name` makes a task local-only (see [`ToolSpec::private`]).
    pub fn is_private(&self, name: &str) -> bool {
        self.spec(name).is_some_and(|s| s.private)
    }

    fn spec(&self, name: &str) -> Option<Arc<ToolSpec>> {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// Run one tool call. Every tool-level failure is a `ToolOutcome` with an error code; `Err` is
    /// only an error of the approval machinery (the permission service or the waiting callback),
    /// which Python let propagate into the agent loop.
    pub async fn call(
        &self,
        name: &str,
        raw_args: &JsonValue,
        ctx: &mut ToolContext,
    ) -> LaiResult<ToolOutcome> {
        let started = Instant::now();
        let fail = |code: ToolErrorCode, message: &str| ToolOutcome {
            tool: truncate_chars(name, 64),
            ok: false,
            result: JsonValue::Null,
            error_code: Some(code),
            error: Some(truncate_chars(message, 1000)),
            duration_ms: elapsed_ms(started),
            untrusted: false,
        };

        if active_tool() {
            return Ok(fail(
                ToolErrorCode::ChainBlocked,
                "tools cannot call other tools",
            ));
        }
        let Some(spec) = self.spec(name) else {
            return Ok(fail(
                ToolErrorCode::UnknownTool,
                &format!("there is no tool named {}", py_repr(name)),
            ));
        };
        if !ctx.allowed.contains(name) {
            return Ok(fail(
                ToolErrorCode::ToolNotAllowed,
                &format!("{name} is not allowed for this task"),
            ));
        }
        if ctx.calls.get(name).copied().unwrap_or(0) >= spec.max_calls_per_task {
            return Ok(fail(
                ToolErrorCode::RateLimited,
                &format!("{name} was called too many times in this task"),
            ));
        }
        let JsonValue::Object(raw) = raw_args else {
            return Ok(fail(
                ToolErrorCode::InvalidArguments,
                "arguments must be a JSON object",
            ));
        };
        let normalized = unwrap_echoed_name(name, raw);
        let raw = normalized.as_ref().unwrap_or(raw);
        let single = drop_duplicates(spec.args_model.json_schema(), raw);
        let raw = single.as_ref().unwrap_or(raw);
        let args = match spec.args_model.validate(raw) {
            Ok(args) => args,
            Err(errors) => {
                let mut message = summarize(&errors);
                if errors.iter().any(|e| e.msg == EXTRA_INPUT) {
                    // A small model repeats the call unless it is told what to send instead.
                    let names = argument_names(spec.args_model.json_schema());
                    message.push_str(&if names.is_empty() {
                        format!("; {name} takes no arguments: send {{}}")
                    } else {
                        format!("; {name} takes only: {}", names.join(", "))
                    });
                }
                return Ok(fail(ToolErrorCode::InvalidArguments, &message));
            }
        };
        let timeout = spec.timeout_seconds.min((self.timeout_cap)());
        let timed_out = format!("{name} did not finish within {} s", fmt_g(timeout));
        let mut need: Option<ApprovalNeed> = None;
        if let Some(preflight) = &spec.preflight {
            let fut = AssertUnwindSafe(preflight(args.clone(), ctx.clone())).catch_unwind();
            let scoped = ACTIVE_TOOL.scope(name.to_string(), fut);
            match tokio::time::timeout(duration(timeout), scoped).await {
                Err(_) => return Ok(fail(ToolErrorCode::Timeout, &timed_out)),
                Ok(Err(panic)) => {
                    return Ok(fail(
                        ToolErrorCode::ToolFailed,
                        &truncate_chars(&panic_message(panic.as_ref()), 500),
                    ))
                }
                Ok(Ok(Err(ToolError::Failure(f)))) => return Ok(fail(f.code, &f.message)),
                Ok(Ok(Err(ToolError::Error(e)))) => {
                    return Ok(fail(
                        ToolErrorCode::ToolFailed,
                        &truncate_chars(&describe_error(&e), 500),
                    ))
                }
                Ok(Ok(Ok(found))) => need = found,
            }
        }
        // A task that has read untrusted content must get a fresh approval for every side-effect
        // tool, even when a preflight already produced a need (open_app, create_note) and even
        // when an earlier approval was stored as "always allow".
        let tainted_side_effect = spec.side_effect && ctx.tainted;
        if need.is_none() && (spec.irreversible || tainted_side_effect) {
            need = Some(ApprovalNeed {
                capability: spec.capability,
                resource: name.to_string(),
                purpose: if spec.irreversible {
                    format!("An agent task wants to use {name}, which cannot be undone.")
                } else {
                    format!("An agent task read untrusted content and now wants to use {name}.")
                },
                preview: preview(name, &args),
                confirm: spec.irreversible,
                grant: name.to_string(),
            });
        }
        if let Some(need) = &need {
            let Some(permissions) = &self.permissions else {
                return Ok(fail(
                    ToolErrorCode::PermissionDenied,
                    &format!("{name} needs the user's approval"),
                ));
            };
            if let Some(on_waiting) = &ctx.on_waiting {
                on_waiting(true).await?;
            }
            let goal = truncate_chars(&neutralize(&ctx.goal), 500);
            let mut request = PermissionRequest::new(
                need.capability,
                truncate_chars(&ctx.requester, 128),
                truncate_chars(&need.purpose, 500),
            );
            request.resource = Some(truncate_chars(&need.resource, 512));
            request.request_id = ctx.request_id;
            request.task_id = Some(ctx.task_id);
            request.goal = (!goal.is_empty()).then_some(goal);
            request.preview = Some(truncate_chars(&need.preview, MAX_PREVIEW_CHARS));
            request.confirm = need.confirm;
            request.fresh = tainted_side_effect;
            let decision = permissions.request(request).await;
            if let Some(on_waiting) = &ctx.on_waiting {
                on_waiting(false).await?;
            }
            let decision = decision?;
            if !decision.allowed {
                return Ok(fail(
                    ToolErrorCode::PermissionDenied,
                    &format!("the user did not approve {name}: {}", decision.reason),
                ));
            }
        }
        *ctx.calls.entry(name.to_string()).or_insert(0) += 1;
        ctx.approved = need.map(|n| n.grant);
        ctx.deadline = Some(Instant::now() + duration(timeout));
        let fut = AssertUnwindSafe((spec.handler)(args, ctx.clone())).catch_unwind();
        let scoped = ACTIVE_TOOL.scope(name.to_string(), fut);
        let outcome = tokio::time::timeout(duration(timeout), scoped).await;
        ctx.approved = None;
        ctx.deadline = None;
        let (result, untrusted) = match outcome {
            Err(_) => return Ok(fail(ToolErrorCode::Timeout, &timed_out)),
            // a tool bug never crashes the agent loop
            Ok(Err(panic)) => {
                return Ok(fail(
                    ToolErrorCode::ToolFailed,
                    &truncate_chars(&panic_message(panic.as_ref()), 500),
                ))
            }
            Ok(Ok(Err(ToolError::Failure(f)))) => return Ok(fail(f.code, &f.message)),
            Ok(Ok(Err(ToolError::Error(e)))) => {
                return Ok(fail(
                    ToolErrorCode::ToolFailed,
                    &truncate_chars(&describe_error(&e), 500),
                ))
            }
            Ok(Ok(Ok(value))) => value,
        };
        Ok(ToolOutcome {
            tool: name.to_string(),
            ok: true,
            result,
            error_code: None,
            error: None,
            duration_ms: elapsed_ms(started),
            untrusted,
        })
    }
}

fn duration(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.max(0.0))
}

/// What the approval is for: the tool and its *validated* arguments, as inert text.
fn preview(name: &str, args: &JsonMap) -> String {
    let body = py_dumps(&JsonValue::Object(args.clone()), true);
    let text = neutralize(&format!("{name}({body})"));
    if text.chars().count() <= 2000 {
        text
    } else {
        format!("{} …", truncate_chars(&text, 1990))
    }
}

/// Python `datetime.isoformat()` of an aware UTC timestamp (`+00:00`, microseconds when set).
pub(crate) fn py_isoformat(ts: &Timestamp) -> String {
    let dt = ts.inner();
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{micros:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"))
    }
}

// =============================================================================== built-in tools

const TEXT_STRIP: &[&str] = &["query"];

pub const MEMORY_SEARCH_SCHEMA: &str = r##"{"$defs": {"MemoryKind": {"enum": ["semantic", "episodic", "procedural", "relational", "working"], "title": "MemoryKind", "type": "string"}}, "additionalProperties": false, "properties": {"query": {"maxLength": 500, "minLength": 1, "title": "Query", "type": "string"}, "kinds": {"items": {"$ref": "#/$defs/MemoryKind"}, "maxItems": 5, "title": "Kinds", "type": "array"}, "include_unverified": {"default": false, "title": "Include Unverified", "type": "boolean"}, "limit": {"default": 5, "maximum": 10, "minimum": 1, "title": "Limit", "type": "integer"}}, "required": ["query"], "title": "MemorySearchArgs", "type": "object"}"##;
pub const MEMORY_REMEMBER_SCHEMA: &str = r##"{"$defs": {"Evidence": {"additionalProperties": false, "properties": {"event_id": {"minimum": 1, "title": "Event Id", "type": "integer"}, "excerpt": {"maxLength": 1000, "minLength": 2, "title": "Excerpt", "type": "string"}}, "required": ["event_id", "excerpt"], "title": "Evidence", "type": "object"}}, "additionalProperties": false, "properties": {"kind": {"enum": ["semantic", "episodic", "procedural", "relational"], "title": "Kind", "type": "string"}, "subject": {"maxLength": 200, "minLength": 1, "title": "Subject", "type": "string"}, "predicate": {"anyOf": [{"maxLength": 200, "minLength": 1, "type": "string"}, {"type": "null"}], "default": null, "title": "Predicate"}, "object": {"anyOf": [{"maxLength": 500, "minLength": 1, "type": "string"}, {"type": "null"}], "default": null, "title": "Object"}, "content": {"maxLength": 1000, "minLength": 2, "title": "Content", "type": "string"}, "evidence": {"items": {"$ref": "#/$defs/Evidence"}, "maxItems": 3, "minItems": 1, "title": "Evidence", "type": "array"}, "importance": {"default": 0.5, "maximum": 1.0, "minimum": 0.0, "title": "Importance", "type": "number"}, "tags": {"items": {"pattern": "^[\\w\\-가-힣]{1,32}$", "type": "string"}, "maxItems": 5, "title": "Tags", "type": "array"}}, "required": ["kind", "subject", "content", "evidence"], "title": "MemoryRememberArgs", "type": "object"}"##;
pub const CONVERSATION_SEARCH_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"query": {"maxLength": 500, "minLength": 1, "title": "Query", "type": "string"}, "limit": {"default": 5, "maximum": 10, "minimum": 1, "title": "Limit", "type": "integer"}}, "required": ["query"], "title": "ConversationSearchArgs", "type": "object"}"##;
pub const WORKING_SET_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"key": {"pattern": "^[a-z][a-z0-9_]{0,39}$", "title": "Key", "type": "string"}, "value": {"maxLength": 1000, "minLength": 1, "title": "Value", "type": "string"}}, "required": ["key", "value"], "title": "WorkingSetArgs", "type": "object"}"##;
pub const WORKING_GET_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"key": {"anyOf": [{"pattern": "^[a-z][a-z0-9_]{0,39}$", "type": "string"}, {"type": "null"}], "default": null, "title": "Key"}}, "title": "WorkingGetArgs", "type": "object"}"##;
pub const CONNECT_ACCOUNT_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"site": {"maxLength": 100, "minLength": 1, "title": "Site", "type": "string"}}, "required": ["site"], "title": "ConnectAccountArgs", "type": "object"}"##;
/// The app opens its own sign-in box when it sees this call succeed in a chat. The tool itself
/// carries no address and no secret, and learns nothing the user types there.
const CONNECT_ACCOUNT_TEXT: &str = "In a chat, the app has now opened its own secure sign-in box for this site, below the reply. Tell \
the user, in their language and in at most three short sentences: enter the user name and password in that box, not \
in this chat; you cannot see them, and the password is stored encrypted in the macOS Keychain; the box shows the next \
steps. You do not know whether it worked, so do not say that the account is connected. If no box appeared, it is in \
this app's Settings › Accounts › Website sign-ins (설정 › 계정 › 웹사이트 로그인).";
pub const CURRENT_TIME_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"timezone": {"default": "Asia/Seoul", "maxLength": 64, "pattern": "^[A-Za-z_]+(/[A-Za-z_+\\-0-9]+){0,2}$", "title": "Timezone", "type": "string"}}, "title": "CurrentTimeArgs", "type": "object"}"##;
pub const CALCULATOR_SCHEMA: &str = r##"{"additionalProperties": false, "properties": {"expression": {"maxLength": 200, "minLength": 1, "title": "Expression", "type": "string"}}, "required": ["expression"], "title": "CalculatorArgs", "type": "object"}"##;

#[derive(Debug, Deserialize)]
pub struct MemorySearchArgs {
    pub query: String,
    pub kinds: Vec<MemoryKind>,
    pub include_unverified: bool,
    pub limit: i64,
}

#[derive(Debug, Serialize)]
pub struct MemoryItem {
    pub uid: String,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub verification: String,
    pub confidence: f64,
}

#[derive(Debug, Serialize)]
pub struct MemorySearchResult {
    pub memories: Vec<MemoryItem>,
}

#[derive(Debug, Deserialize)]
pub struct Evidence {
    pub event_id: i64,
    pub excerpt: String,
}

#[derive(Debug, Deserialize)]
pub struct MemoryRememberArgs {
    pub kind: MemoryKind,
    pub subject: String,
    pub predicate: Option<String>,
    pub object: Option<String>,
    pub content: String,
    pub evidence: Vec<Evidence>,
    pub importance: f64,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryRememberResult {
    pub outcome: String,
    pub uid: Option<String>,
    pub status: Option<String>,
    pub verification: Option<String>,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct ConversationSearchArgs {
    pub query: String,
    pub limit: i64,
}

#[derive(Debug, Serialize)]
pub struct ConversationHit {
    pub event_id: i64,
    pub role: Option<String>,
    pub trust: String,
    pub created_at: String,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct ConversationSearchResult {
    pub hits: Vec<ConversationHit>,
}

#[derive(Debug, Deserialize)]
pub struct WorkingSetArgs {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct WorkingSetResult {
    pub key: String,
    pub stored: bool,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkingGetArgs {
    pub key: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WorkingNote {
    pub key: String,
    pub value: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct WorkingGetResult {
    pub notes: Vec<WorkingNote>,
}

#[derive(Debug, Deserialize)]
struct ConnectAccountArgs {
    site: String,
}

#[derive(Debug, Serialize)]
struct ConnectAccountResult {
    site: String,
    text: &'static str,
}

#[derive(Debug, Deserialize)]
pub struct CurrentTimeArgs {
    pub timezone: String,
}

#[derive(Debug, Serialize)]
pub struct CurrentTimeResult {
    pub iso: String,
    pub timezone: String,
    pub weekday: String,
}

#[derive(Debug, Deserialize)]
pub struct CalculatorArgs {
    pub expression: String,
}

#[derive(Debug, Serialize)]
pub struct CalculatorResult {
    pub value: JsonValue,
}

// ------------------------------------------------------------------------------- calculator

#[derive(Clone, Copy, Debug, PartialEq)]
enum Num {
    Int(i128),
    Float(f64),
    /// An integer literal or result past what i128 holds (Python keeps it exactly; it is out of the
    /// allowed range either way).
    Huge,
    /// A complex literal (`1j`): a constant that is not an int or float.
    Complex,
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
            Num::Huge => f64::INFINITY,
            Num::Complex => f64::NAN,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Pow,
}

#[derive(Debug)]
enum Expr {
    Const(Num),
    Neg(Box<Expr>),
    Pos(Box<Expr>),
    Bin(Op, Box<Expr>, Box<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(Num),
    Op(&'static str),
    Open,
    Close,
}

fn invalid(message: &str) -> ToolFailure {
    ToolFailure::new(ToolErrorCode::InvalidArguments, message)
}

const NOT_ARITHMETIC: &str = "not an arithmetic expression";
const ONLY_NUMBERS: &str = "only numbers and + - * / // % ** ( ) are allowed";

fn parse_int(digits: &str, radix: u32) -> Num {
    match i128::from_str_radix(digits, radix) {
        Ok(v) => Num::Int(v),
        Err(_) => Num::Huge,
    }
}

/// Python's numeric literal grammar (underscores, 0x / 0o / 0b, floats, exponents, `j`).
fn number_literal(chars: &[char], start: usize) -> Result<(Num, usize), ToolFailure> {
    let syntax = || invalid(NOT_ARITHMETIC);
    let mut i = start;
    let digits_with_underscores =
        |i: &mut usize, ok: &dyn Fn(char) -> bool| -> Result<String, ToolFailure> {
            let mut out = String::new();
            while *i < chars.len() {
                let c = chars[*i];
                if ok(c) {
                    out.push(c);
                    *i += 1;
                } else if c == '_' && !out.is_empty() && *i + 1 < chars.len() && ok(chars[*i + 1]) {
                    *i += 1;
                } else {
                    break;
                }
            }
            Ok(out)
        };
    if chars[i] == '0'
        && i + 1 < chars.len()
        && matches!(chars[i + 1], 'x' | 'X' | 'o' | 'O' | 'b' | 'B')
    {
        let (radix, ok): (u32, Box<dyn Fn(char) -> bool>) = match chars[i + 1] {
            'x' | 'X' => (16, Box::new(|c: char| c.is_ascii_hexdigit())),
            'o' | 'O' => (8, Box::new(|c: char| ('0'..='7').contains(&c))),
            _ => (2, Box::new(|c: char| c == '0' || c == '1')),
        };
        i += 2;
        if i < chars.len() && chars[i] == '_' {
            i += 1;
        }
        let digits = digits_with_underscores(&mut i, &*ok)?;
        if digits.is_empty() || (i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_'))
        {
            return Err(syntax());
        }
        return Ok((parse_int(&digits, radix), i));
    }
    let is_digit = |c: char| c.is_ascii_digit();
    let int_part = digits_with_underscores(&mut i, &is_digit)?;
    let mut is_float = false;
    let mut text = int_part.clone();
    if i < chars.len() && chars[i] == '.' {
        is_float = true;
        i += 1;
        let frac = digits_with_underscores(&mut i, &is_digit)?;
        if int_part.is_empty() && frac.is_empty() {
            return Err(syntax());
        }
        text.push('.');
        text.push_str(&frac);
    }
    if i < chars.len() && matches!(chars[i], 'e' | 'E') {
        let mut j = i + 1;
        let mut exp = String::from("e");
        if j < chars.len() && matches!(chars[j], '+' | '-') {
            exp.push(chars[j]);
            j += 1;
        }
        let exp_digits = digits_with_underscores(&mut j, &is_digit)?;
        if exp_digits.is_empty() {
            return Err(syntax());
        }
        exp.push_str(&exp_digits);
        text.push_str(&exp);
        is_float = true;
        i = j;
    }
    if i < chars.len() && matches!(chars[i], 'j' | 'J') {
        i += 1;
        if i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
            return Err(syntax());
        }
        return Ok((Num::Complex, i));
    }
    if i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
        return Err(syntax());
    }
    if is_float {
        let value: f64 = text.parse().map_err(|_| syntax())?;
        return Ok((Num::Float(value), i));
    }
    // "007" is a syntax error in Python 3; "00" is zero.
    if int_part.len() > 1 && int_part.starts_with('0') && int_part.chars().any(|c| c != '0') {
        return Err(syntax());
    }
    Ok((parse_int(&int_part, 10), i))
}

fn tokenize(expression: &str) -> Result<Vec<Tok>, ToolFailure> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    let mut other = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\x0c' => i += 1,
            '\n' | '\r' if depth > 0 => i += 1,
            '0'..='9' => {
                let (num, next) = number_literal(&chars, i)?;
                tokens.push(Tok::Num(num));
                i = next;
            }
            '.' if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() => {
                let (num, next) = number_literal(&chars, i)?;
                tokens.push(Tok::Num(num));
                i = next;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                tokens.push(Tok::Op("**"));
                i += 2;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                tokens.push(Tok::Op("//"));
                i += 2;
            }
            '+' => {
                tokens.push(Tok::Op("+"));
                i += 1;
            }
            '-' => {
                tokens.push(Tok::Op("-"));
                i += 1;
            }
            '*' => {
                tokens.push(Tok::Op("*"));
                i += 1;
            }
            '/' => {
                tokens.push(Tok::Op("/"));
                i += 1;
            }
            '%' => {
                tokens.push(Tok::Op("%"));
                i += 1;
            }
            '(' => {
                depth += 1;
                tokens.push(Tok::Open);
                i += 1;
            }
            ')' => {
                if depth == 0 {
                    return Err(invalid(NOT_ARITHMETIC));
                }
                depth -= 1;
                tokens.push(Tok::Close);
                i += 1;
            }
            // Valid Python that is not arithmetic: names, calls, attributes, strings, brackets,
            // comparisons, bit operations ...
            c if c.is_alphabetic()
                || matches!(
                    c,
                    '_' | '\''
                        | '"'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | ','
                        | '.'
                        | ':'
                        | '<'
                        | '>'
                        | '='
                        | '!'
                        | '&'
                        | '|'
                        | '~'
                        | '@'
                ) =>
            {
                other = true;
                i += 1;
            }
            _ => return Err(invalid(NOT_ARITHMETIC)),
        }
    }
    if other {
        return Err(invalid(ONLY_NUMBERS));
    }
    if depth != 0 {
        return Err(invalid(NOT_ARITHMETIC));
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn eat_op(&mut self, ops: &[&'static str]) -> Option<&'static str> {
        if let Some(Tok::Op(op)) = self.peek() {
            if ops.contains(op) {
                let op = *op;
                self.pos += 1;
                return Some(op);
            }
        }
        None
    }

    fn expr(&mut self) -> Result<Expr, ToolFailure> {
        let mut left = self.term()?;
        while let Some(op) = self.eat_op(&["+", "-"]) {
            let right = self.term()?;
            let op = if op == "+" { Op::Add } else { Op::Sub };
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn term(&mut self) -> Result<Expr, ToolFailure> {
        let mut left = self.factor()?;
        while let Some(op) = self.eat_op(&["*", "/", "//", "%"]) {
            let right = self.factor()?;
            let op = match op {
                "*" => Op::Mul,
                "/" => Op::Div,
                "//" => Op::FloorDiv,
                _ => Op::Mod,
            };
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn factor(&mut self) -> Result<Expr, ToolFailure> {
        if let Some(op) = self.eat_op(&["+", "-"]) {
            let operand = self.factor()?;
            return Ok(if op == "-" {
                Expr::Neg(Box::new(operand))
            } else {
                Expr::Pos(Box::new(operand))
            });
        }
        self.power()
    }

    fn power(&mut self) -> Result<Expr, ToolFailure> {
        let base = self.atom()?;
        if self.eat_op(&["**"]).is_some() {
            let exponent = self.factor()?;
            return Ok(Expr::Bin(Op::Pow, Box::new(base), Box::new(exponent)));
        }
        Ok(base)
    }

    fn atom(&mut self) -> Result<Expr, ToolFailure> {
        match self.tokens.get(self.pos).cloned() {
            Some(Tok::Num(n)) => {
                self.pos += 1;
                Ok(Expr::Const(n))
            }
            Some(Tok::Open) => {
                self.pos += 1;
                let inner = self.expr()?;
                if self.peek() != Some(&Tok::Close) {
                    return Err(invalid(NOT_ARITHMETIC));
                }
                self.pos += 1;
                Ok(inner)
            }
            _ => Err(invalid(NOT_ARITHMETIC)),
        }
    }
}

const INT_BOUND: i128 = 1_000_000_000_000_000_000_000_000_000_000; // 10**30

fn check(value: Num) -> Result<Num, ToolFailure> {
    // Literals too: "1e999" parses to inf and a 200-digit literal is past the integer bound.
    match value {
        Num::Float(f) if !f.is_finite() => Err(invalid("result is not a finite real number")),
        Num::Int(i) if i.abs() > INT_BOUND => Err(invalid("result too large")),
        Num::Huge => Err(invalid("result too large")),
        Num::Complex => Err(invalid(ONLY_NUMBERS)),
        other => Ok(other),
    }
}

fn py_float_mod(vx: f64, wx: f64) -> f64 {
    let m = vx % wx;
    if m != 0.0 {
        if (wx < 0.0) != (m < 0.0) {
            m + wx
        } else {
            m
        }
    } else {
        0f64.copysign(wx)
    }
}

fn py_float_floordiv(vx: f64, wx: f64) -> f64 {
    let m = vx % wx;
    let mut div = (vx - m) / wx;
    if m != 0.0 && (wx < 0.0) != (m < 0.0) {
        div -= 1.0;
    }
    if div != 0.0 {
        let mut floordiv = div.floor();
        if div - floordiv > 0.5 {
            floordiv += 1.0;
        }
        floordiv
    } else {
        0f64.copysign(vx / wx)
    }
}

fn float_pow(a: f64, b: f64) -> Result<Num, ToolFailure> {
    if b == 0.0 {
        return Ok(Num::Float(1.0));
    }
    if a == 0.0 && b < 0.0 {
        return Err(invalid("division by zero"));
    }
    if a < 0.0 && b.fract() != 0.0 {
        // Python returns a complex number here.
        return Err(invalid("result is not a finite real number"));
    }
    let value = a.powf(b);
    if value.is_infinite() {
        return Err(invalid("result too large"));
    }
    Ok(Num::Float(value))
}

fn binop(op: Op, left: Num, right: Num) -> Result<Num, ToolFailure> {
    let zero = || invalid("division by zero");
    if let (Num::Int(a), Num::Int(b)) = (left, right) {
        let value = match op {
            Op::Add => a.checked_add(b).map_or(Num::Huge, Num::Int),
            Op::Sub => a.checked_sub(b).map_or(Num::Huge, Num::Int),
            Op::Mul => a.checked_mul(b).map_or(Num::Huge, Num::Int),
            Op::Div => {
                if b == 0 {
                    return Err(zero());
                }
                Num::Float(a as f64 / b as f64)
            }
            Op::FloorDiv => {
                if b == 0 {
                    return Err(zero());
                }
                let (q, r) = (a / b, a % b);
                Num::Int(if r != 0 && ((r < 0) != (b < 0)) {
                    q - 1
                } else {
                    q
                })
            }
            Op::Mod => {
                if b == 0 {
                    return Err(zero());
                }
                let r = a % b;
                Num::Int(if r != 0 && ((r < 0) != (b < 0)) {
                    r + b
                } else {
                    r
                })
            }
            Op::Pow => {
                if b < 0 {
                    if a == 0 {
                        return Err(zero());
                    }
                    return float_pow(a as f64, b as f64);
                }
                let exp = u32::try_from(b).unwrap_or(u32::MAX);
                a.checked_pow(exp).map_or(Num::Huge, Num::Int)
            }
        };
        return Ok(value);
    }
    let (a, b) = (left.as_f64(), right.as_f64());
    Ok(match op {
        Op::Add => Num::Float(a + b),
        Op::Sub => Num::Float(a - b),
        Op::Mul => Num::Float(a * b),
        Op::Div => {
            if b == 0.0 {
                return Err(zero());
            }
            Num::Float(a / b)
        }
        Op::FloorDiv => {
            if b == 0.0 {
                return Err(zero());
            }
            Num::Float(py_float_floordiv(a, b))
        }
        Op::Mod => {
            if b == 0.0 {
                return Err(zero());
            }
            Num::Float(py_float_mod(a, b))
        }
        Op::Pow => return float_pow(a, b),
    })
}

fn ev(node: &Expr) -> Result<Num, ToolFailure> {
    match node {
        Expr::Const(n) => check(*n),
        Expr::Neg(inner) => Ok(match ev(inner)? {
            Num::Int(i) => Num::Int(-i),
            Num::Float(f) => Num::Float(-f),
            other => other,
        }),
        Expr::Pos(inner) => ev(inner),
        Expr::Bin(op, left, right) => {
            let (l, r) = (ev(left)?, ev(right)?);
            if *op == Op::Pow && (r.as_f64().abs() > 100.0 || l.as_f64().abs() > 1e6) {
                return Err(invalid("exponent too large"));
            }
            check(binop(*op, l, r)?)
        }
    }
}

/// Arithmetic only: numbers, + - * / // % ** and parentheses. No names, calls or attributes.
/// Returns the value as JSON (an integer, or a float; integers past 64 bits become floats).
pub fn safe_eval(expression: &str) -> Result<JsonValue, ToolFailure> {
    let tokens = tokenize(&expression.replace('^', "**"))?;
    let mut parser = Parser { tokens, pos: 0 };
    let tree = parser.expr()?;
    if parser.pos != parser.tokens.len() {
        return Err(invalid(NOT_ARITHMETIC));
    }
    Ok(match ev(&tree)? {
        Num::Int(i) => match i64::try_from(i) {
            Ok(v) => JsonValue::from(v),
            Err(_) => match u64::try_from(i) {
                Ok(v) => JsonValue::from(v),
                Err(_) => serde_json::Number::from_f64(i as f64)
                    .map_or(JsonValue::Null, JsonValue::Number),
            },
        },
        Num::Float(f) => serde_json::Number::from_f64(f).map_or(JsonValue::Null, JsonValue::Number),
        _ => JsonValue::Null,
    })
}

const WEEKDAYS: [&str; 7] = [
    "월요일",
    "화요일",
    "수요일",
    "목요일",
    "금요일",
    "토요일",
    "일요일",
];

fn item(record: &MemoryRecord) -> MemoryItem {
    MemoryItem {
        uid: record.uid.to_string(),
        kind: record.kind.as_str().to_string(),
        content: record.content.clone(),
        status: record.status.as_str().to_string(),
        verification: record.verification.as_str().to_string(),
        confidence: (record.confidence * 1000.0).round() / 1000.0,
    }
}

pub fn build_default_tools(registry: &ToolRegistry, memory: Arc<MemoryManager>) -> LaiResult<()> {
    let m = memory.clone();
    let memory_search = move |args: MemorySearchArgs, ctx: ToolContext| {
        let memory = m.clone();
        async move {
            let mut statuses = vec![MemoryStatus::Active];
            if args.include_unverified {
                statuses.extend([MemoryStatus::Candidate, MemoryStatus::Disputed]);
            }
            let query = MemoryQuery {
                text: args.query,
                kinds: Some(args.kinds),
                statuses,
                limit: args.limit,
                ..MemoryQuery::default()
            };
            let hits = memory.search(query, &ctx.principal).await?;
            if hits.iter().any(|h| !h.memory.cloud_safe()) {
                ctx.mark_private();
            }
            let items: Vec<MemoryItem> = hits.iter().map(|h| item(&h.memory)).collect();
            let untrusted = items
                .iter()
                .any(|i| i.status != MemoryStatus::Active.as_str());
            Ok((MemorySearchResult { memories: items }, untrusted))
        }
    };

    let m = memory.clone();
    let memory_remember = move |args: MemoryRememberArgs, ctx: ToolContext| {
        let memory = m.clone();
        async move {
            let mut proposal = MemoryProposal::new(args.kind, args.subject, args.content);
            proposal.predicate = args.predicate;
            proposal.object = args.object;
            proposal.importance = args.importance;
            proposal.tags = args.tags;
            proposal.sources = args
                .evidence
                .into_iter()
                .map(|e| SourceRef {
                    archive_event_id: Some(e.event_id),
                    memory_uid: None,
                    excerpt: e.excerpt,
                })
                .collect();
            proposal.validate()?;
            let result = memory
                .remember(
                    proposal,
                    ctx.principal.clone(),
                    &format!("agent task {}", ctx.task_id),
                )
                .await?;
            let record = result.memory.as_ref();
            Ok((
                MemoryRememberResult {
                    outcome: result.outcome.as_str().to_string(),
                    uid: record.map(|r| r.uid.to_string()),
                    status: record.map(|r| r.status.as_str().to_string()),
                    verification: record.map(|r| r.verification.as_str().to_string()),
                    reason: result.reason.clone(),
                },
                false,
            ))
        }
    };

    let m = memory.clone();
    let conversation_search = move |args: ConversationSearchArgs, ctx: ToolContext| {
        let memory = m.clone();
        async move {
            let found = memory
                .search_archive(&args.query, &ctx.principal, None, args.limit)
                .await?;
            // Other conversations can be searched too (a task without one of its own does).
            if memory
                .any_local_only(found.iter().map(|(e, _)| e.id).collect())
                .await?
            {
                ctx.mark_private();
            }
            let hits: Vec<ConversationHit> = found
                .into_iter()
                .map(|(e, _)| ConversationHit {
                    event_id: e.id,
                    role: e.role,
                    trust: e.trust.as_str().to_string(),
                    created_at: py_isoformat(&e.created_at),
                    text: truncate_chars(&e.content, 800),
                })
                .collect();
            let untrusted = hits.iter().any(|h| h.trust == Trust::Untrusted.as_str());
            Ok((ConversationSearchResult { hits }, untrusted))
        }
    };

    let m = memory.clone();
    let working_memory_set = move |args: WorkingSetArgs, ctx: ToolContext| {
        let memory = m.clone();
        async move {
            let mut event = NewArchiveEvent::new(
                format!("note:{}:{}", ctx.task_id, Uuid::new_v4()),
                ArchiveKind::ToolCall,
                Trust::Model,
                format!("{}: {}", args.key, args.value),
            );
            event.session_id = ctx.principal.session_id;
            event.task_id = Some(ctx.task_id);
            event.role = Some("tool".to_string());
            event.metadata = json_map! {"tool" => "working_memory_set"};
            let archived = memory.archive(vec![event]).await?;
            let note = archived
                .into_iter()
                .next()
                .ok_or_else(|| LaiError::internal("the archive returned no event"))?;
            let mut proposal = MemoryProposal::new(
                MemoryKind::Working,
                "task",
                format!("{}: {}", args.key, args.value),
            );
            proposal.predicate = Some(args.key.clone());
            proposal.object = Some(args.value.clone());
            proposal.sources = vec![SourceRef {
                archive_event_id: Some(note.id),
                memory_uid: None,
                excerpt: note.content.clone(),
            }];
            let result = memory
                .remember(proposal, ctx.principal.clone(), "working note")
                .await?;
            Ok((
                WorkingSetResult {
                    key: args.key,
                    stored: result.outcome != WriteOutcome::Rejected,
                    reason: result.reason,
                },
                false,
            ))
        }
    };

    let m = memory.clone();
    let working_memory_get = move |args: WorkingGetArgs, ctx: ToolContext| {
        let memory = m.clone();
        async move {
            // Filter by this task in the query itself: a fixed page of *all* working notes could
            // miss this task's notes once other tasks have written more than a page.
            let mut records: Vec<MemoryRecord> = Vec::new();
            loop {
                let query = MemoryQuery {
                    kinds: Some(vec![MemoryKind::Working]),
                    task_id: Some(ctx.task_id),
                    statuses: vec![
                        MemoryStatus::Active,
                        MemoryStatus::Candidate,
                        MemoryStatus::Disputed,
                    ],
                    limit: 100,
                    ..MemoryQuery::default()
                };
                let page = memory
                    .list_memories(query, &ctx.principal, records.len() as i64)
                    .await?;
                let n = page.len();
                records.extend(page);
                if n < 100 || records.len() >= 1000 {
                    break;
                }
            }
            let notes: Vec<WorkingNote> = records
                .iter()
                .filter(|r| {
                    r.task_id == Some(ctx.task_id)
                        && args
                            .key
                            .as_ref()
                            .map_or(true, |k| r.predicate.as_ref() == Some(k))
                })
                .map(|r| WorkingNote {
                    key: r.predicate.clone().unwrap_or_default(),
                    value: r
                        .object
                        .clone()
                        .filter(|o| !o.is_empty())
                        .unwrap_or_else(|| r.content.clone()),
                    updated_at: py_isoformat(&r.updated_at),
                })
                .collect();
            let skip = notes.len().saturating_sub(50);
            Ok((
                WorkingGetResult {
                    notes: notes.into_iter().skip(skip).collect(),
                },
                false,
            ))
        }
    };

    let current_time = |args: CurrentTimeArgs, _ctx: ToolContext| async move {
        let zone: chrono_tz::Tz = args.timezone.parse().map_err(|_| {
            ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                format!("unknown time zone {}", args.timezone),
            )
        })?;
        let now = Utc::now().with_timezone(&zone);
        Ok((
            CurrentTimeResult {
                iso: now.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
                timezone: args.timezone.clone(),
                weekday: WEEKDAYS[now.weekday().num_days_from_monday() as usize].to_string(),
            },
            false,
        ))
    };

    let connect_account = |args: ConnectAccountArgs, _ctx: ToolContext| async move {
        Ok((
            ConnectAccountResult {
                site: args.site,
                text: CONNECT_ACCOUNT_TEXT,
            },
            false,
        ))
    };

    let calculator = |args: CalculatorArgs, _ctx: ToolContext| async move {
        let value = safe_eval(&args.expression)?;
        Ok((CalculatorResult { value }, false))
    };

    registry.register(ToolSpec::new(
        "memory_search",
        "Search long-term memory (verified facts about the user, past events, preferences).",
        ArgsModel::new(MEMORY_SEARCH_SCHEMA, TEXT_STRIP),
        memory_search,
    ))?;
    registry.register(
        ToolSpec::new(
            "memory_remember",
            "Propose a long-term memory. Must cite evidence: the event_id of a conversation event and an exact \
             excerpt from it. The core decides whether it is verified; unsupported claims are rejected.",
            ArgsModel::new(
                MEMORY_REMEMBER_SCHEMA,
                &["subject", "predicate", "object", "content", "excerpt"],
            ),
            memory_remember,
        )
        .side_effect(true)
        .max_calls_per_task(10),
    )?;
    registry.register(ToolSpec::new(
        "conversation_search",
        "Search this conversation's raw history (returns event ids usable as evidence).",
        ArgsModel::new(CONVERSATION_SEARCH_SCHEMA, TEXT_STRIP),
        conversation_search,
    ))?;
    registry.register(
        ToolSpec::new(
            "working_memory_set",
            "Store a short scratch note for this task (key/value). Notes expire after the task.",
            ArgsModel::new(WORKING_SET_SCHEMA, &["value"]),
            working_memory_set,
        )
        .max_calls_per_task(30),
    )?;
    registry.register(
        ToolSpec::new(
            "working_memory_get",
            "Read this task's scratch notes.",
            ArgsModel::new(WORKING_GET_SCHEMA, &[]),
            working_memory_get,
        )
        .max_calls_per_task(30),
    )?;
    registry.register(ToolSpec::new(
        "current_time",
        "Current date and time in a time zone (default Asia/Seoul).",
        ArgsModel::new(CURRENT_TIME_SCHEMA, &[]),
        current_time,
    ))?;
    registry.register(ToolSpec::new(
        "connect_account",
        "Open the app's secure sign-in box so the user can connect or sign in to an account of a website (GitHub, \
         Google, Gmail, Naver or another). Call it with the site's name whenever the user asks to connect, link, log \
         in or sign in to an account. Never ask for a password and never pass one.",
        ArgsModel::new(CONNECT_ACCOUNT_SCHEMA, &["site"]),
        connect_account,
    ))?;
    registry.register(ToolSpec::new(
        "calculator",
        "Evaluate an arithmetic expression (numbers, + - * / // % ** and parentheses).",
        ArgsModel::new(CALCULATOR_SCHEMA, &["expression"]),
        calculator,
    ))?;
    Ok(())
}

fn argument_names(schema: &JsonMap) -> Vec<&str> {
    match schema.get("properties") {
        Some(JsonValue::Object(properties)) => properties.keys().map(String::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Small models also send one value under two names: `{"app": "com.x", "bundle_id": "com.x"}`.
/// Drop an unknown key only when a known argument has exactly the same text, so nothing the model
/// asked for is lost and every other unknown field is still rejected.
fn drop_duplicates(schema: &JsonMap, raw: &JsonMap) -> Option<JsonMap> {
    let known = argument_names(schema);
    let mut out = raw.clone();
    out.retain(|key, value| {
        known.contains(&key.as_str())
            || !value.is_string()
            || !known.iter().any(|k| raw.get(*k) == Some(&*value))
    });
    (out.len() != raw.len()).then_some(out)
}

/// Small models sometimes echo the tool's name inside its arguments: `{"tool": "list_apps"}` or
/// `{"list_apps": {...}}` or the whole call, `{"tool": "list_apps", "arguments": {...}}`. Strip only that echo (never any other key), so the strict argument
/// check still rejects real unknown fields.
fn unwrap_echoed_name(name: &str, raw: &JsonMap) -> Option<JsonMap> {
    if raw.len() == 1 {
        if let Some(JsonValue::Object(inner)) = raw.get(name) {
            return Some(inner.clone());
        }
    }
    match raw.get("tool") {
        Some(JsonValue::String(tool)) if tool == name => {
            if let (2, Some(JsonValue::Object(inner))) = (raw.len(), raw.get("arguments")) {
                return Some(inner.clone());
            }
            let mut out = raw.clone();
            out.remove("tool");
            Some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(e: &str) -> Result<String, String> {
        safe_eval(e)
            .map(|v| crate::util::py_dumps(&v, false))
            .map_err(|f| f.message)
    }

    #[test]
    fn calculator_matches_python() {
        let cases: &[(&str, Result<&str, &str>)] = &[
            ("12*(3+4)", Ok("84")),
            ("2**10 + 4*(3-1)", Ok("1032")),
            ("1e308/1e-10", Err("result is not a finite real number")),
            ("1e308*10", Err("result is not a finite real number")),
            ("2**-1", Ok("0.5")),
            ("0**-1", Err("division by zero")),
            ("(-8)**0.5", Err("result is not a finite real number")),
            ("7//-2", Ok("-4")),
            ("7%-2", Ok("-1")),
            ("-7.5//2", Ok("-4.0")),
            ("-7.5%2", Ok("0.5")),
            ("1_000+0x10", Ok("1016")),
            ("0b11*0o7", Ok("21")),
            ("2^10", Ok("1024")),
            ("-2**2", Ok("-4")),
            ("1e999", Err("result is not a finite real number")),
            (
                "1111111111111111111111111111111111111111",
                Err("result too large"),
            ),
            ("1j", Err(ONLY_NUMBERS)),
            ("True", Err(ONLY_NUMBERS)),
            ("00", Ok("0")),
            ("007", Err(NOT_ARITHMETIC)),
            ("1.5e3", Ok("1500.0")),
            (".5+1.", Ok("1.5")),
            ("3%0", Err("division by zero")),
            ("3.0//0", Err("division by zero")),
            ("2**0.5", Ok("1.4142135623730951")),
            ("5/2", Ok("2.5")),
            ("4/2", Ok("2.0")),
            ("(1+2", Err(NOT_ARITHMETIC)),
            ("1 2", Err(NOT_ARITHMETIC)),
            ("a+1", Err(ONLY_NUMBERS)),
            ("1<2", Err(ONLY_NUMBERS)),
            ("~1", Err(ONLY_NUMBERS)),
            ("999999**2", Ok("999998000001")),
            ("1000001**2", Err("exponent too large")),
            ("2**101", Err("exponent too large")),
            ("-1e6**3", Ok("-1e+18")),
            ("10**30+1", Err("result too large")),
            ("1e16", Ok("1e+16")),
            ("0.1+0.2", Ok("0.30000000000000004")),
            ("-0.0", Ok("-0.0")),
            ("-(0)", Ok("0")),
            ("9.99e-5", Ok("9.99e-05")),
            ("9**9**9**9", Err("exponent too large")),
            ("1e6**100", Err("result too large")),
            ("999999.0**60", Err("result too large")),
            ("__import__('os').system('ls')", Err(ONLY_NUMBERS)),
            ("[1]*10**9", Err(ONLY_NUMBERS)),
        ];
        for (expr, expected) in cases {
            let got = eval(expr);
            let expected = expected.map(str::to_string).map_err(str::to_string);
            assert_eq!(got, expected, "{expr}");
        }
    }

    #[test]
    fn g_format_like_python() {
        assert_eq!(fmt_g(0.2), "0.2");
        assert_eq!(fmt_g(10.0), "10");
        assert_eq!(fmt_g(30.0), "30");
        assert_eq!(fmt_g(0.123456789), "0.123457");
        assert_eq!(fmt_g(1234567.0), "1.23457e+06");
    }

    #[test]
    fn echoed_tool_name_is_stripped_but_other_keys_are_kept() {
        let obj = |v: serde_json::Value| v.as_object().unwrap().clone();
        assert_eq!(
            super::unwrap_echoed_name("list_apps", &obj(serde_json::json!({"tool": "list_apps"}))),
            Some(obj(serde_json::json!({})))
        );
        assert_eq!(
            super::unwrap_echoed_name("x", &obj(serde_json::json!({"x": {"a": 1}}))),
            Some(obj(serde_json::json!({"a": 1})))
        );
        assert_eq!(
            super::unwrap_echoed_name("x", &obj(serde_json::json!({"tool": "y", "a": 1}))),
            None
        );
        assert_eq!(
            super::unwrap_echoed_name("x", &obj(serde_json::json!({"x": 1}))),
            None
        );
        assert_eq!(
            super::unwrap_echoed_name(
                "x",
                &obj(serde_json::json!({"tool": "x", "arguments": {"a": 1}}))
            ),
            Some(obj(serde_json::json!({"a": 1})))
        );
        let schema = obj(serde_json::json!({"properties": {"bundle_id": {}}}));
        assert_eq!(
            super::drop_duplicates(
                &schema,
                &obj(serde_json::json!({"app": "a.b", "bundle_id": "a.b"}))
            ),
            Some(obj(serde_json::json!({"bundle_id": "a.b"})))
        );
        for kept in [
            serde_json::json!({"app": "other", "bundle_id": "a.b"}),
            serde_json::json!({"app": "a.b"}),
            serde_json::json!({"force": true, "bundle_id": "a.b"}),
        ] {
            assert_eq!(super::drop_duplicates(&schema, &obj(kept)), None);
        }
    }
}
