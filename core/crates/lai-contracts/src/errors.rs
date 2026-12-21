//! Error taxonomy and stable error codes.
//!
//! Every error raised deliberately by the core is a [`LaiError`] carrying a stable [`ErrorCode`].
//! The IPC layer maps errors to structured error responses with
//! [`crate::ipc::error_payload_from_error`]; anything that is not a deliberate error is reported as
//! `INTERNAL_ERROR` with a sanitized message (the original is only logged).

use std::fmt;

use uuid::Uuid;

use crate::base::{JsonMap, JsonValue};

crate::str_enum! {
    /// Stable, wire-visible error codes. Never rename or reuse a value.
    pub enum ErrorCode {
        BadFrame = "BAD_FRAME",
        FrameTooLarge = "FRAME_TOO_LARGE",
        UnsupportedProtocolVersion = "UNSUPPORTED_PROTOCOL_VERSION",
        ValidationFailed = "VALIDATION_FAILED",
        UnknownMessageType = "UNKNOWN_MESSAGE_TYPE",
        ProtocolViolation = "PROTOCOL_VIOLATION",
        DuplicateRequestId = "DUPLICATE_REQUEST_ID",
        AuthRequired = "AUTH_REQUIRED",
        AuthFailed = "AUTH_FAILED",
        PeerRejected = "PEER_REJECTED",
        Timeout = "TIMEOUT",
        Cancelled = "CANCELLED",
        ResourceExhausted = "RESOURCE_EXHAUSTED",
        ShuttingDown = "SHUTTING_DOWN",
        NotFound = "NOT_FOUND",
        PermissionDenied = "PERMISSION_DENIED",
        Conflict = "CONFLICT",
        Suspended = "SUSPENDED",
        ModelNotLoaded = "MODEL_NOT_LOADED",
        ModelLoadFailed = "MODEL_LOAD_FAILED",
        ModelCrashed = "MODEL_CRASHED",
        ModelError = "MODEL_ERROR",
        MemoryCapExceeded = "MEMORY_CAP_EXCEEDED",
        ContextOverflow = "CONTEXT_OVERFLOW",
        BrowserUnavailable = "BROWSER_UNAVAILABLE",
        BrowserError = "BROWSER_ERROR",
        AutomationUnavailable = "AUTOMATION_UNAVAILABLE",
        UserActive = "USER_ACTIVE",
        PermissionNotGranted = "PERMISSION_NOT_GRANTED",
        ActionNotAllowed = "ACTION_NOT_ALLOWED",
        StorageError = "STORAGE_ERROR",
        DatabaseCorrupt = "DATABASE_CORRUPT",
        MigrationFailed = "MIGRATION_FAILED",
        ConfigInvalid = "CONFIG_INVALID",
        LifecycleError = "LIFECYCLE_ERROR",
        InternalError = "INTERNAL_ERROR",
    }
}

impl ErrorCode {
    /// Codes a client may retry.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            ErrorCode::Timeout
                | ErrorCode::ResourceExhausted
                | ErrorCode::ShuttingDown
                | ErrorCode::Suspended
                | ErrorCode::ModelCrashed
                | ErrorCode::UserActive
        )
    }
}

/// Which Python exception class an error corresponds to. Mostly informational; a few call sites
/// distinguish them (e.g. a security-policy violation vs. a plain permission denial).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Lai,
    Protocol,
    FrameTooLarge,
    Authentication,
    RequestTimeout,
    RequestCancelled,
    ResourceExhausted,
    ShuttingDown,
    NotFound,
    PermissionDenied,
    Storage,
    DatabaseCorrupt,
    Migration,
    Config,
    SecurityPolicy,
    Lifecycle,
    Internal,
    Conflict,
    Suspended,
    ModelNotLoaded,
    ModelLoad,
    ModelCrashed,
    MemoryCapExceeded,
    ContextOverflow,
    Model,
    BrowserUnavailable,
    Browser,
    /// An operation failed inside the browser worker (`reason` is set).
    BrowserOp,
}

impl ErrorKind {
    pub fn default_code(&self) -> ErrorCode {
        use ErrorKind as K;
        match self {
            K::Lai | K::Internal => ErrorCode::InternalError,
            K::Protocol => ErrorCode::ValidationFailed,
            K::FrameTooLarge => ErrorCode::FrameTooLarge,
            K::Authentication => ErrorCode::AuthFailed,
            K::RequestTimeout => ErrorCode::Timeout,
            K::RequestCancelled => ErrorCode::Cancelled,
            K::ResourceExhausted => ErrorCode::ResourceExhausted,
            K::ShuttingDown => ErrorCode::ShuttingDown,
            K::NotFound => ErrorCode::NotFound,
            K::PermissionDenied | K::SecurityPolicy => ErrorCode::PermissionDenied,
            K::Storage => ErrorCode::StorageError,
            K::DatabaseCorrupt => ErrorCode::DatabaseCorrupt,
            K::Migration => ErrorCode::MigrationFailed,
            K::Config => ErrorCode::ConfigInvalid,
            K::Lifecycle => ErrorCode::LifecycleError,
            K::Conflict => ErrorCode::Conflict,
            K::Suspended => ErrorCode::Suspended,
            K::ModelNotLoaded => ErrorCode::ModelNotLoaded,
            K::ModelLoad => ErrorCode::ModelLoadFailed,
            K::ModelCrashed => ErrorCode::ModelCrashed,
            K::MemoryCapExceeded => ErrorCode::MemoryCapExceeded,
            K::ContextOverflow => ErrorCode::ContextOverflow,
            K::Model => ErrorCode::ModelError,
            K::BrowserUnavailable => ErrorCode::BrowserUnavailable,
            K::Browser | K::BrowserOp => ErrorCode::BrowserError,
        }
    }
}

/// A deliberate core error.
///
/// The payload is boxed ([`LaiErrorInner`]) so `Result<T, LaiError>` stays small: the error is
/// one pointer wide instead of ~216 bytes, which keeps every fallible function's return value
/// compact. Field reads and writes work as before through `Deref`/`DerefMut`.
#[derive(Clone, Debug, PartialEq)]
pub struct LaiError(Box<LaiErrorInner>);

/// The payload of a [`LaiError`].
#[derive(Clone, Debug, PartialEq)]
pub struct LaiErrorInner {
    pub kind: ErrorKind,
    pub code: ErrorCode,
    pub message: String,
    pub details: JsonMap,
    pub request_id: Option<Uuid>,
    /// `BrowserOpError.reason`: `NEEDS_APPROVAL`, `NEEDS_CONFIRM`, `BLOCKED`, `STALE_REF`, `INVALID`,
    /// `NO_SESSION`, `TIMEOUT` or `BROWSER_ERROR`.
    pub reason: Option<String>,
    /// `BrowserOpError.info`.
    pub info: JsonMap,
}

impl std::ops::Deref for LaiError {
    type Target = LaiErrorInner;

    fn deref(&self) -> &LaiErrorInner {
        &self.0
    }
}

impl std::ops::DerefMut for LaiError {
    fn deref_mut(&mut self) -> &mut LaiErrorInner {
        &mut self.0
    }
}

pub type LaiResult<T> = Result<T, LaiError>;

impl LaiError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self(Box::new(LaiErrorInner {
            kind,
            code: kind.default_code(),
            message: message.into(),
            details: JsonMap::new(),
            request_id: None,
            reason: None,
            info: JsonMap::new(),
        }))
    }

    /// A plain `LAIError` with an explicit code.
    pub fn with_code(code: ErrorCode, message: impl Into<String>) -> Self {
        let mut err = Self::new(ErrorKind::Lai, message);
        err.code = code;
        err
    }

    /// Consumes the error and returns its message without cloning it.
    pub fn into_message(self) -> String {
        self.0.message
    }

    pub fn code(mut self, code: ErrorCode) -> Self {
        self.code = code;
        self
    }

    pub fn details(mut self, details: JsonMap) -> Self {
        self.details = details;
        self
    }

    pub fn detail(mut self, key: &str, value: impl Into<JsonValue>) -> Self {
        self.details.insert(key.to_string(), value.into());
        self
    }

    pub fn request_id(mut self, request_id: Uuid) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn retryable(&self) -> bool {
        self.code.retryable()
    }

    pub fn is(&self, kind: ErrorKind) -> bool {
        self.kind == kind
    }

    /// `BrowserOpError(reason, message, details)`.
    pub fn browser_op(
        reason: impl Into<String>,
        message: impl Into<String>,
        info: JsonMap,
    ) -> Self {
        let mut err = Self::new(ErrorKind::BrowserOp, message);
        err.reason = Some(reason.into());
        err.info = info;
        err
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, message)
    }
    pub fn frame_too_large(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::FrameTooLarge, message)
    }
    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Authentication, message)
    }
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::RequestTimeout, message)
    }
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::RequestCancelled, message)
    }
    pub fn resource_exhausted(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ResourceExhausted, message)
    }
    pub fn shutting_down(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ShuttingDown, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::PermissionDenied, message)
    }
    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Storage, message)
    }
    pub fn database_corrupt(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::DatabaseCorrupt, message)
    }
    pub fn migration(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Migration, message)
    }
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, message)
    }
    pub fn security_policy(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::SecurityPolicy, message)
    }
    pub fn lifecycle(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Lifecycle, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Conflict, message)
    }
    pub fn suspended(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Suspended, message)
    }
    pub fn model_not_loaded(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ModelNotLoaded, message)
    }
    pub fn model_load(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ModelLoad, message)
    }
    pub fn model_crashed(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ModelCrashed, message)
    }
    pub fn memory_cap_exceeded(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::MemoryCapExceeded, message)
    }
    pub fn context_overflow(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ContextOverflow, message)
    }
    pub fn model(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Model, message)
    }
    pub fn browser_unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::BrowserUnavailable, message)
    }
    pub fn browser(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Browser, message)
    }
    /// No automation helper is available.
    pub fn automation_unavailable(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::AutomationUnavailable, message)
    }
    /// The user is using the keyboard or mouse: automation paused for them.
    pub fn user_active(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::UserActive, message)
    }
    /// A macOS privacy permission the action needs was not granted.
    pub fn permission_not_granted(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::PermissionNotGranted, message)
    }
    /// The action is not on the fixed automation allowlist.
    pub fn action_not_allowed(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::ActionNotAllowed, message)
    }
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, message)
    }
}

impl fmt::Display for LaiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for LaiError {}

/// Build a `Vec<JsonValue>` from any iterable of JSON-convertible values.
pub fn json_list<T: Into<JsonValue>>(values: impl IntoIterator<Item = T>) -> Vec<JsonValue> {
    values.into_iter().map(Into::into).collect()
}
