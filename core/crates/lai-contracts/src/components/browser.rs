//! Browser Manager: a sandboxed, headless Chromium driven by a worker subprocess.
//!
//! * Everything a page returns (text, element names, values, titles, URLs) is **untrusted data**.
//!   It is never treated as an instruction, and reading it taints the agent task that asked for it.
//! * Pages are addressed by *refs*: integers assigned by the latest snapshot. Actions take a ref,
//!   never a CSS selector or script, so the model cannot run code in the page.
//! * An origin policy is enforced on every request inside the browser (see
//!   [`crate::browser_policy`]).
//! * Form submissions, logins (password fields) and file uploads need a fresh, explicitly
//!   confirmed, one-time approval for each action.
//! * Browser memory is measured and limited on its own. It is not part of the 15 GB model budget.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, LiteralFalse, LiteralTrue, Timestamp};
use crate::errors::{LaiError, LaiResult};

crate::str_enum! {
    pub enum OriginDecision {
        Allow = "allow",
        Ask = "ask",
        Block = "block",
    }
}

crate::str_enum! {
    /// How sensitive an action is, decided by the worker from the live page (not by the model).
    pub enum ActionClass {
        /// snapshot, scroll, back
        Read = "read",
        /// click a plain control, type into a field, choose an option
        Interact = "interact",
        /// follow a link (the origin policy still applies)
        Navigate = "navigate",
        /// submits a form
        Submit = "submit",
        /// submits a form with a password field, or types into a password field
        Login = "login",
        /// sets a file on a file input
        Upload = "upload",
    }
}

impl ActionClass {
    pub fn needs_confirm(&self) -> bool {
        matches!(
            self,
            ActionClass::Submit | ActionClass::Login | ActionClass::Upload
        )
    }
}

crate::str_enum! {
    pub enum BrowserKey {
        Enter = "Enter",
        Tab = "Tab",
        Escape = "Escape",
        ArrowDown = "ArrowDown",
        ArrowUp = "ArrowUp",
        PageDown = "PageDown",
        PageUp = "PageUp",
        Space = "Space",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserElement {
    /// At least 1.
    pub r#ref: i64,
    pub tag: String,
    pub role: String,
    pub name: String,
    #[serde(default)]
    pub input_type: Option<String>,
    /// Current value of a field. Never the value of a password field.
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub in_form: bool,
    /// The control submits its form (submit button, image input).
    #[serde(default)]
    pub submits: bool,
}

/// A snapshot of the current page. Untrusted: it is data from the web.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserPage {
    pub session_id: Uuid,
    pub url: String,
    pub origin: String,
    pub title: String,
    pub text: String,
    /// At most 300 elements.
    pub elements: Vec<BrowserElement>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub untrusted: LiteralTrue,
}

/// The worker's classification of an action on the live page, shown in approvals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionCheck {
    pub action_class: ActionClass,
    /// What the user is asked about, e.g. `click "Sign in" (login form → https://x.example)`.
    pub description: String,
    pub page_origin: String,
    /// Where a submission would go (the form's action origin), if any.
    #[serde(default)]
    pub target_origin: Option<String>,
}

crate::str_enum! {
    pub enum BrowserSessionState {
        Ready = "ready",
        Busy = "busy",
        Closed = "closed",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserSessionInfo {
    pub id: Uuid,
    pub owner: String,
    pub task_id: Option<Uuid>,
    pub state: BrowserSessionState,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// Origins the user approved for this session (beyond the allow list); at most 100.
    #[serde(default)]
    pub approved_origins: Vec<String>,
    pub created_at: Timestamp,
    pub last_used_at: Timestamp,
}

/// Browser memory, accounted separately from the model memory budget (never reserved in it).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserMemory {
    pub measured_bytes: Option<i64>,
    pub limit_bytes: i64,
    pub processes: i64,
    #[serde(default)]
    pub counts_toward_model_budget: LiteralFalse,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserStatus {
    pub enabled: bool,
    pub available: bool,
    pub backend: Option<String>,
    pub executable: Option<String>,
    pub worker_pid: Option<i64>,
    pub sessions: Vec<BrowserSessionInfo>,
    pub memory: BrowserMemory,
}

/// `BrowserOpError.reason` values.
pub mod op_reason {
    /// Origin not allowed yet (`info["origin"]`).
    pub const NEEDS_APPROVAL: &str = "NEEDS_APPROVAL";
    /// The action needs a confirmed approval (`info["action_class"]`).
    pub const NEEDS_CONFIRM: &str = "NEEDS_CONFIRM";
    pub const BLOCKED: &str = "BLOCKED";
    pub const STALE_REF: &str = "STALE_REF";
    pub const INVALID: &str = "INVALID";
    pub const NO_SESSION: &str = "NO_SESSION";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const BROWSER_ERROR: &str = "BROWSER_ERROR";
}

/// `BrowserOpError(reason, message, details)`: an operation failed inside the browser worker.
pub fn browser_op_error(reason: &str, message: impl Into<String>, info: JsonMap) -> LaiError {
    LaiError::browser_op(reason, message, info)
}

/// The worker process (one Chromium, one isolated browser context per session).
#[async_trait]
pub trait BrowserWorkerHost: Send + Sync {
    fn pid(&self) -> Option<i64>;
    fn alive(&self) -> bool;
    async fn start(&self) -> LaiResult<JsonMap>;
    async fn call(&self, op: &str, timeout: f64, args: JsonMap) -> LaiResult<JsonMap>;
    fn process_ids(&self) -> Vec<i64>;
    async fn shutdown(&self, timeout: f64);
}
