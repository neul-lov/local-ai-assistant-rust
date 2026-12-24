//! Browser Manager: sessions in the sandboxed browser worker, the origin policy, and its memory.
//!
//! * The worker (one headless Chromium, no TCP port) starts on first use and stops when the last
//!   session closes or the core stops. Each session is a separate browser context (own cookies and
//!   storage).
//! * The origin policy is enforced twice: here before a navigation is requested, and inside the
//!   worker on every request the page makes (so redirects, links and scripts cannot get around it).
//! * Origins the user approves are remembered for the session only; a persistent grant (`always`)
//!   is kept by the permission service and re-applied to new sessions.
//! * Memory is measured over the worker's whole process group and limited by
//!   `browser.memory_limit_mb`. It is never reserved in the model memory governor: the browser
//!   cannot block a model load, and a model cannot be evicted for a web page. Over the limit, the
//!   least recently used sessions close.
//!
//! The worker host lives in the infrastructure layer and is reached only through
//! [`BrowserWorkerHost`].

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use tokio::task::JoinHandle;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::browser_policy::{parse_origin, py_repr, OriginPolicy};
use lai_contracts::components::browser::{
    op_reason, ActionCheck, ActionClass, BrowserElement, BrowserMemory, BrowserPage,
    BrowserSessionInfo, BrowserSessionState, BrowserStatus, BrowserWorkerHost, OriginDecision,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::{json_map, JsonMap, JsonValue};

use crate::util::{py_float_repr, truncate_chars};

pub const OP_TIMEOUT: f64 = 30.0;
/// First pause before a navigation is retried; it doubles per retry up to [`RETRY_DELAY_MAX`].
pub const RETRY_DELAY_FIRST: Duration = Duration::from_millis(500);
pub const RETRY_DELAY_MAX: Duration = Duration::from_secs(4);
/// Most retries `browser.navigation_retries` can ask for.
pub const MAX_NAVIGATION_RETRIES: i64 = 5;

/// Chromium network errors worth a second try: the connection or the network failed, the request
/// timed out, or the server closed without answering. A name that cannot resolve, a certificate
/// problem, a blocked or aborted request and anything else is final.
const TRANSIENT_NET_ERRORS: &[&str] = &[
    "net::ERR_CONNECTION_RESET",
    "net::ERR_CONNECTION_CLOSED",
    "net::ERR_CONNECTION_ABORTED",
    "net::ERR_CONNECTION_FAILED",
    "net::ERR_CONNECTION_REFUSED",
    "net::ERR_CONNECTION_TIMED_OUT",
    "net::ERR_TIMED_OUT",
    "net::ERR_EMPTY_RESPONSE",
    "net::ERR_NETWORK_CHANGED",
    "net::ERR_NETWORK_IO_SUSPENDED",
    "net::ERR_INTERNET_DISCONNECTED",
    "net::ERR_ADDRESS_UNREACHABLE",
    "net::ERR_PROXY_CONNECTION_FAILED",
    "net::ERR_HTTP2_PROTOCOL_ERROR",
    "net::ERR_QUIC_PROTOCOL_ERROR",
];

/// Whether a failed `navigate` may be sent again. Only the worker's own answers count: its
/// timeout (`TIMEOUT`) and a transient network error. A refusal, a closed session, a worker that
/// stopped answering and every other failure end the navigation.
pub fn retryable_navigation_error(err: &LaiError) -> bool {
    match err.reason.as_deref() {
        Some(op_reason::TIMEOUT) => true,
        Some(op_reason::BROWSER_ERROR) => err
            .info
            .get("net_error")
            .and_then(JsonValue::as_str)
            .is_some_and(|name| TRANSIENT_NET_ERRORS.contains(&name)),
        _ => false,
    }
}

/// The pause before retry number `retry` (1-based).
pub fn navigation_retry_delay(retry: u32) -> Duration {
    RETRY_DELAY_FIRST
        .saturating_mul(1 << retry.saturating_sub(1).min(8))
        .min(RETRY_DELAY_MAX)
}
pub const HOUSEKEEPING_SECONDS: f64 = 15.0;
const NO_BROWSER_CHECK: Duration = Duration::from_secs(600);
pub const MIB: i64 = 1024 * 1024;
/// How many finished download ids are remembered so each one is audited only once.
const AUDITED_DOWNLOAD_IDS: usize = 4096;

pub type HostFactory = Arc<dyn Fn() -> Arc<dyn BrowserWorkerHost> + Send + Sync>;
/// A setting read when needed (`browser.enabled`, `browser.max_sessions`, ...).
pub type Setting = Arc<dyn Fn(&str) -> JsonValue + Send + Sync>;
/// `(measured bytes, process count)` of the worker's process group, by its leader's pid.
pub type GroupFootprint = Arc<dyn Fn(i64) -> (Option<i64>, i64) + Send + Sync>;
/// Called with the session id and the reason when a session closes (task finished, idle,
/// memory, user).
pub type ClosedCallback = Arc<dyn Fn(Uuid, String) -> BoxFuture<'static, ()> + Send + Sync>;

/// Gets the cookies of a saved sign-in back when a session that used it closes.
#[async_trait]
pub trait LoginSink: Send + Sync {
    async fn session_closed(&self, login_id: Uuid, applied_at: Timestamp, cookies: Vec<JsonValue>);
}

/// Create the downloads folder (0700) if needed; refuse a symlink or anything but a directory,
/// so downloads can only land in the folder itself.
pub fn prepare_downloads_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if meta.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(err) => Err(err),
    }
}

/// Python truthiness of a setting value.
fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        JsonValue::String(s) => !s.is_empty(),
        JsonValue::Array(a) => !a.is_empty(),
        JsonValue::Object(o) => !o.is_empty(),
    }
}

/// Python `int(value)` of a setting value (0 when it is not a number).
fn as_int(value: &JsonValue) -> i64 {
    match value {
        JsonValue::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        JsonValue::Bool(b) => i64::from(*b),
        JsonValue::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Python `str(value)` of a value received from the worker.
pub(crate) fn py_str(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => s.clone(),
        other => py_repr_value(other),
    }
}

fn py_repr_value(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "None".into(),
        JsonValue::Bool(true) => "True".into(),
        JsonValue::Bool(false) => "False".into(),
        JsonValue::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => match n.as_u64() {
                Some(u) => u.to_string(),
                None => py_float_repr(n.as_f64().unwrap_or(0.0)),
            },
        },
        JsonValue::String(s) => py_repr(s),
        JsonValue::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(py_repr_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        JsonValue::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `str(raw.get(key, ""))`.
fn get_str(raw: &JsonMap, key: &str) -> String {
    raw.get(key).map(py_str).unwrap_or_default()
}

fn get_truthy(raw: &JsonMap, key: &str) -> bool {
    raw.get(key).is_some_and(truthy)
}

fn string_list(value: &JsonValue) -> Vec<String> {
    match value {
        JsonValue::Array(items) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    }
}

/// Lax int validation of an element ref (int, integral float or numeric string), at least 1.
fn element_ref(value: Option<&JsonValue>) -> Option<i64> {
    let parsed = match value? {
        JsonValue::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9.2e18)
                .map(|f| f as i64)
        }),
        JsonValue::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    (parsed >= 1).then_some(parsed)
}

struct Session {
    id: Uuid,
    owner: String,
    task_id: Option<Uuid>,
    created_at: Timestamp,
    last_used_at: Timestamp,
    approved: BTreeSet<String>,
    url: Option<String>,
    title: Option<String>,
    busy: i64,
    /// Saved website sign-ins applied to this session, and when.
    logins: Vec<(Uuid, Timestamp)>,
}

impl Session {
    fn info(&self) -> BrowserSessionInfo {
        BrowserSessionInfo {
            id: self.id,
            owner: truncate_chars(&self.owner, 128),
            task_id: self.task_id,
            state: if self.busy != 0 {
                BrowserSessionState::Busy
            } else {
                BrowserSessionState::Ready
            },
            url: self.url.clone(),
            title: self.title.clone(),
            approved_origins: self.approved.iter().take(100).cloned().collect(),
            created_at: self.created_at,
            last_used_at: self.last_used_at,
        }
    }
}

type SessionRef = Arc<Mutex<Session>>;

fn lock(session: &SessionRef) -> std::sync::MutexGuard<'_, Session> {
    session.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps a session marked busy while a worker call runs (also when the call is cancelled).
struct Busy(SessionRef);

impl Busy {
    fn new(session: SessionRef) -> Self {
        lock(&session).busy += 1;
        Self(session)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut session = lock(&self.0);
        session.busy -= 1;
        session.last_used_at = utc_now();
    }
}

/// Constructor arguments of [`BrowserManager`].
pub struct BrowserConfig {
    pub host_factory: Option<HostFactory>,
    pub executable: Option<String>,
    pub setting: Setting,
    pub audit: Arc<dyn AuditSink>,
    pub uploads_dir: PathBuf,
    pub max_upload_bytes: i64,
    /// The isolated folder finished downloads go to (`<data>/downloads`); `None`: downloads are
    /// always denied.
    pub downloads_dir: Option<PathBuf>,
    pub footprint: GroupFootprint,
    /// Python default: `"cdp-pipe"`.
    pub backend: String,
    /// Python default: `true`.
    pub config_enabled: bool,
}

struct Inner {
    host_factory: Option<HostFactory>,
    executable: Option<String>,
    setting: Setting,
    audit: Arc<dyn AuditSink>,
    uploads_dir: PathBuf,
    max_upload_bytes: i64,
    downloads_dir: Option<PathBuf>,
    footprint: GroupFootprint,
    backend: String,
    config_enabled: bool,
    host: Mutex<Option<Arc<dyn BrowserWorkerHost>>>,
    /// The browser started: housekeeping has something to do.
    started: Arc<tokio::sync::Notify>,
    start_lock: tokio::sync::Mutex<()>,
    /// Serializes session admission and closing: the cap check, shedding, `open` in the worker
    /// and the "empty → stop the worker" decision. Without it two concurrent `open_session`
    /// calls both pass the check and exceed `browser.max_sessions`, and closing the last session
    /// could stop the worker while another session is being opened in it.
    session_gate: tokio::sync::Mutex<()>,
    sessions: Mutex<HashMap<Uuid, SessionRef>>,
    /// The last `configure` sent to the worker (origin lists and downloads).
    policy_key: Mutex<Option<JsonMap>>,
    /// Downloads already audited as finished.
    audited_downloads: Mutex<HashSet<String>>,
    housekeeping: Mutex<Option<JoinHandle<()>>>,
    last_measured: Mutex<(Option<i64>, i64)>,
    stopping: std::sync::atomic::AtomicBool,
    on_closed: Mutex<Vec<ClosedCallback>>,
    login_sink: Mutex<Option<Arc<dyn LoginSink>>>,
}

#[derive(Clone)]
pub struct BrowserManager {
    inner: Arc<Inner>,
}

impl BrowserManager {
    pub const NAME: &'static str = "browser";

    pub fn new(config: BrowserConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                host_factory: config.host_factory,
                executable: config.executable,
                setting: config.setting,
                audit: config.audit,
                uploads_dir: config.uploads_dir,
                max_upload_bytes: config.max_upload_bytes,
                downloads_dir: config.downloads_dir,
                footprint: config.footprint,
                backend: config.backend,
                config_enabled: config.config_enabled,
                host: Mutex::new(None),
                start_lock: tokio::sync::Mutex::new(()),
                session_gate: tokio::sync::Mutex::new(()),
                sessions: Mutex::new(HashMap::new()),
                policy_key: Mutex::new(None),
                audited_downloads: Mutex::new(HashSet::new()),
                started: Arc::default(),
                housekeeping: Mutex::new(None),
                last_measured: Mutex::new((None, 0)),
                stopping: std::sync::atomic::AtomicBool::new(false),
                on_closed: Mutex::new(Vec::new()),
                login_sink: Mutex::new(None),
            }),
        }
    }

    /// Python `on_closed.append(...)`.
    pub fn add_on_closed(&self, callback: ClosedCallback) {
        self.inner
            .on_closed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(callback);
    }

    pub fn set_login_sink(&self, sink: Arc<dyn LoginSink>) {
        *self
            .inner
            .login_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Put a saved sign-in's session cookies into this session's private browser context.
    pub async fn apply_login(
        &self,
        session_id: Uuid,
        login_id: Uuid,
        cookies: JsonValue,
    ) -> LaiResult<()> {
        let session = self.get(session_id)?;
        self.call(&session, "set_cookies", json_map! {"cookies" => cookies})
            .await?;
        lock(&session).logins.push((login_id, utc_now()));
        Ok(())
    }

    /// Whether this session already uses the sign-in.
    pub fn has_login(&self, session_id: Uuid, login_id: Uuid) -> bool {
        self.get(session_id)
            .is_ok_and(|s| lock(&s).logins.iter().any(|(id, _)| *id == login_id))
    }

    /// Before a session closes: give the sign-ins it used their renewed cookies back.
    async fn return_logins(&self, session: &SessionRef, host: &Arc<dyn BrowserWorkerHost>) {
        let (id, logins) = {
            let s = lock(session);
            (s.id, s.logins.clone())
        };
        let sink = self
            .inner
            .login_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (Some(sink), false) = (sink, logins.is_empty()) else {
            return;
        };
        let args = json_map! {"session" => id.to_string()};
        let Ok(result) = host.call("cookies", OP_TIMEOUT, args).await else {
            return;
        };
        if let Some(JsonValue::Array(cookies)) = result.get("cookies") {
            for (login_id, applied_at) in logins {
                sink.session_closed(login_id, applied_at, cookies.clone())
                    .await;
            }
        }
    }

    // ------------------------------------------------------------------ state

    fn stopping(&self) -> bool {
        self.inner
            .stopping
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn host(&self) -> Option<Arc<dyn BrowserWorkerHost>> {
        self.inner
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_host(
        &self,
        host: Option<Arc<dyn BrowserWorkerHost>>,
    ) -> Option<Arc<dyn BrowserWorkerHost>> {
        let starts = host.is_some();
        let old = std::mem::replace(
            &mut *self.inner.host.lock().unwrap_or_else(|e| e.into_inner()),
            host,
        );
        if starts {
            self.inner.started.notify_one();
        }
        old
    }

    fn session_map(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, SessionRef>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn all_sessions(&self) -> Vec<SessionRef> {
        self.session_map().values().cloned().collect()
    }

    fn setting(&self, key: &str) -> JsonValue {
        (self.inner.setting)(key)
    }

    pub fn available(&self) -> bool {
        self.inner.host_factory.is_some() && self.inner.executable.is_some()
    }

    pub fn enabled(&self) -> bool {
        self.inner.config_enabled && truthy(&self.setting("browser.enabled"))
    }

    fn limit_bytes(&self) -> i64 {
        as_int(&self.setting("browser.memory_limit_mb")) * MIB
    }

    fn allowed_list(&self) -> Vec<String> {
        string_list(&self.setting("browser.allowed_origins"))
    }

    fn blocked_list(&self) -> Vec<String> {
        string_list(&self.setting("browser.blocked_origins"))
    }

    fn policy(&self) -> OriginPolicy {
        OriginPolicy::from_lists(&self.allowed_list(), &self.blocked_list())
    }

    pub fn memory(&self) -> BrowserMemory {
        let mut measured = (None, 0);
        if let Some(host) = self.host() {
            if host.alive() {
                if let Some(pid) = host.pid() {
                    measured = (self.inner.footprint)(pid);
                    *self
                        .inner
                        .last_measured
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = measured;
                }
            }
        }
        BrowserMemory {
            measured_bytes: measured.0,
            limit_bytes: self.limit_bytes(),
            processes: measured.1,
            counts_toward_model_budget: Default::default(),
        }
    }

    pub fn sessions(&self) -> Vec<BrowserSessionInfo> {
        let mut infos: Vec<BrowserSessionInfo> =
            self.all_sessions().iter().map(|s| lock(s).info()).collect();
        infos.sort_by_key(|s| s.created_at);
        infos
    }

    pub fn status(&self) -> BrowserStatus {
        let host = self.host();
        let available = self.available();
        BrowserStatus {
            enabled: self.enabled(),
            available,
            backend: available.then(|| self.inner.backend.clone()),
            executable: self.inner.executable.clone(),
            worker_pid: host.filter(|h| h.alive()).and_then(|h| h.pid()),
            sessions: self.sessions(),
            memory: self.memory(),
        }
    }

    pub fn session_for_task(&self, task_id: Uuid) -> Option<Uuid> {
        self.all_sessions().iter().find_map(|s| {
            let s = lock(s);
            (s.task_id == Some(task_id)).then_some(s.id)
        })
    }

    // ------------------------------------------------------------------ lifecycle

    async fn ensure_worker(&self) -> LaiResult<Arc<dyn BrowserWorkerHost>> {
        if !self.enabled() {
            return Err(LaiError::browser_unavailable(
                "the browser is turned off in settings",
            ));
        }
        let (Some(factory), Some(_)) = (&self.inner.host_factory, &self.inner.executable) else {
            return Err(LaiError::browser_unavailable(
                "no Chromium was found on this Mac (nothing is downloaded automatically)",
            ));
        };
        if self.stopping() {
            return Err(LaiError::browser_unavailable("the core is stopping"));
        }
        let _guard = self.inner.start_lock.lock().await;
        if let Some(host) = self.host() {
            if host.alive() {
                self.sync_policy(&host).await?;
                return Ok(host);
            }
            self.forget_worker("the browser stopped").await;
        }
        let host = factory();
        host.start().await?;
        self.set_host(Some(host.clone()));
        *self
            .inner
            .policy_key
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.sync_policy(&host).await?;
        self.audit_event(
            "browser.worker_start",
            AuditOutcome::Success,
            json_map! {"pid" => host.pid().unwrap_or(0)},
        )
        .await;
        Ok(host)
    }

    /// `browser.downloads_enabled` with a usable downloads folder: what the worker is told.
    fn download_config(&self) -> JsonValue {
        let Some(dir) = self.inner.downloads_dir.as_ref() else {
            return JsonValue::Null;
        };
        if !truthy(&self.setting("browser.downloads_enabled")) {
            return JsonValue::Null;
        }
        if let Err(err) = prepare_downloads_dir(dir) {
            log::warn!(
                target: "lai_core.application.browser",
                "downloads stay off: {err}"
            );
            return JsonValue::Null;
        }
        let timeout = as_int(&self.setting("browser.download_timeout_seconds")).max(1);
        let max_mb = as_int(&self.setting("browser.download_max_mb")).max(1);
        serde_json::json!({
            "dir": dir.display().to_string(),
            "timeout_seconds": timeout,
            "max_bytes": max_mb.saturating_mul(MIB),
        })
    }

    async fn sync_policy(&self, host: &Arc<dyn BrowserWorkerHost>) -> LaiResult<()> {
        let key = json_map! {
            "allowed" => self.allowed_list(),
            "blocked" => self.blocked_list(),
            "downloads" => self.download_config(),
        };
        let current = self
            .inner
            .policy_key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if current.as_ref() != Some(&key) {
            host.call("configure", OP_TIMEOUT, key.clone()).await?;
            *self
                .inner
                .policy_key
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(key);
        }
        Ok(())
    }

    /// The session's downloads (newest last) and whether downloads are on. Finished ones are
    /// audited once (name, size, origin; never content).
    pub async fn downloads(&self, session_id: Uuid) -> LaiResult<(bool, Vec<JsonMap>)> {
        let session = self.get(session_id)?;
        if let Some(host) = self.host() {
            self.sync_policy(&host).await?;
        }
        let result = self.call(&session, "downloads", JsonMap::new()).await?;
        let enabled = truthy(result.get("enabled").unwrap_or(&JsonValue::Null));
        let list: Vec<JsonMap> = match result.get("downloads") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_object().cloned())
                .collect(),
            _ => Vec::new(),
        };
        for item in &list {
            let id = get_str(item, "id");
            let state = get_str(item, "state");
            if state == "in_progress" || id.is_empty() {
                continue;
            }
            let fresh = {
                let mut audited = self
                    .inner
                    .audited_downloads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if audited.len() >= AUDITED_DOWNLOAD_IDS {
                    audited.clear();
                }
                audited.insert(id.clone())
            };
            if fresh {
                let origin = parse_origin(&get_str(item, "url"))
                    .map(|o| o.to_string())
                    .unwrap_or_default();
                self.audit_event(
                    "browser.download",
                    if state == "completed" {
                        AuditOutcome::Success
                    } else {
                        AuditOutcome::Failure
                    },
                    json_map! {
                        "session_id" => session_id.to_string(),
                        "state" => state,
                        "name" => item.get("name").cloned().unwrap_or(JsonValue::Null),
                        "bytes" => item.get("received_bytes").cloned().unwrap_or(JsonValue::Null),
                        "origin" => origin,
                    },
                )
                .await;
            }
        }
        Ok((enabled, list))
    }

    /// Stop one of the session's downloads; its partial file is removed.
    pub async fn cancel_download(&self, session_id: Uuid, download_id: &str) -> LaiResult<String> {
        let session = self.get(session_id)?;
        let result = self
            .call(
                &session,
                "cancel_download",
                json_map! {"download" => download_id},
            )
            .await?;
        Ok(get_str(&result, "state"))
    }

    async fn forget_worker(&self, reason: &str) {
        let ids: Vec<Uuid> = self.session_map().keys().copied().collect();
        for session_id in ids {
            let removed = self.session_map().remove(&session_id);
            if let Some(session) = removed {
                let id = lock(&session).id;
                self.notify_closed(id, reason).await;
            }
        }
        if let Some(host) = self.set_host(None) {
            host.shutdown(10.0).await;
        }
    }

    async fn stop_worker(&self) {
        if let Some(host) = self.set_host(None) {
            host.shutdown(10.0).await;
            self.audit_event("browser.worker_stop", AuditOutcome::Success, JsonMap::new())
                .await;
        }
    }

    // ------------------------------------------------------------------ sessions

    pub async fn open_session(
        &self,
        owner: &str,
        task_id: Option<Uuid>,
        approved: Option<HashSet<String>>,
    ) -> LaiResult<Uuid> {
        // One admission at a time: the cap check, the shedding, the worker `open` and the
        // session's insertion into the map are one step.
        let _gate = self.inner.session_gate.lock().await;
        let limit = as_int(&self.setting("browser.max_sessions"));
        // Make room: close idle sessions, least recently used first, until one more fits (the
        // limit may have dropped below the open count, e.g. under system pressure).
        if self.shed_sessions_locked(limit - 1).await >= limit.max(1) {
            return Err(LaiError::conflict(format!(
                "{limit} browser sessions are already in use"
            )));
        }
        let host = self.ensure_worker().await?;
        let session_id = Uuid::new_v4();
        let now = utc_now();
        host.call(
            "open",
            OP_TIMEOUT,
            json_map! {"session" => session_id.to_string()},
        )
        .await?;
        let session = Arc::new(Mutex::new(Session {
            id: session_id,
            owner: owner.to_string(),
            task_id,
            created_at: now,
            last_used_at: now,
            approved: BTreeSet::new(),
            url: None,
            title: None,
            busy: 0,
            logins: Vec::new(),
        }));
        self.session_map().insert(session_id, session.clone());
        let mut origins: Vec<String> = approved.unwrap_or_default().into_iter().collect();
        origins.sort();
        for origin in origins {
            if let Err(err) = self.approve_on(&session, &origin).await {
                // Do not leave a half-open session behind when an approval cannot be applied.
                self.close_session_locked(session_id, "could not be opened", "core")
                    .await;
                return Err(err);
            }
        }
        self.audit_event(
            "browser.session_open",
            AuditOutcome::Success,
            json_map! {
                "session_id" => session_id.to_string(),
                "task_id" => task_id.map_or(JsonValue::Null, |t| t.to_string().into()),
                "owner" => truncate_chars(owner, 128),
            },
        )
        .await;
        Ok(session_id)
    }

    pub async fn close_session(&self, session_id: Uuid, reason: &str, actor: &str) -> bool {
        let _gate = self.inner.session_gate.lock().await;
        self.close_session_locked(session_id, reason, actor).await
    }

    /// [`Self::close_session`] with the session gate already held.
    async fn close_session_locked(&self, session_id: Uuid, reason: &str, actor: &str) -> bool {
        let Some(removed) = self.session_map().remove(&session_id) else {
            return false;
        };
        if let Some(host) = self.host() {
            if host.alive() {
                self.return_logins(&removed, &host).await;
                let _ = host
                    .call(
                        "close",
                        OP_TIMEOUT,
                        json_map! {"session" => session_id.to_string()},
                    )
                    .await;
            }
        }
        self.audit_event(
            "browser.session_close",
            AuditOutcome::Success,
            json_map! {
                "session_id" => session_id.to_string(),
                "reason" => truncate_chars(reason, 200),
                "by" => truncate_chars(actor, 128),
            },
        )
        .await;
        self.notify_closed(session_id, reason).await;
        if self.session_map().is_empty() && !self.stopping() {
            // No sessions (and no open in progress, it would hold the gate): give the memory back.
            self.stop_worker().await;
        }
        true
    }

    pub async fn close_for_task(&self, task_id: Uuid) {
        if let Some(session_id) = self.session_for_task(task_id) {
            self.close_session(session_id, "agent task finished", "core")
                .await;
        }
    }

    async fn notify_closed(&self, session_id: Uuid, reason: &str) {
        let callbacks = self
            .inner
            .on_closed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for callback in callbacks {
            let _ = AssertUnwindSafe(callback(session_id, reason.to_string()))
                .catch_unwind()
                .await;
        }
    }

    fn get(&self, session_id: Uuid) -> LaiResult<SessionRef> {
        self.session_map()
            .get(&session_id)
            .cloned()
            .ok_or_else(|| LaiError::not_found("this browser session is closed"))
    }

    async fn approve_on(&self, session: &SessionRef, origin: &str) -> LaiResult<()> {
        let host = self.ensure_worker().await?;
        let id = lock(session).id;
        let result = host
            .call(
                "approve_origin",
                OP_TIMEOUT,
                json_map! {"session" => id.to_string(), "origin" => origin},
            )
            .await?;
        let approved = result
            .get("origin")
            .map(py_str)
            .unwrap_or_else(|| origin.to_string());
        lock(session).approved.insert(approved);
        Ok(())
    }

    pub async fn approve_origin(&self, session_id: Uuid, origin: &str) -> LaiResult<()> {
        let session = self.get(session_id)?;
        self.approve_on(&session, origin).await
    }

    // ------------------------------------------------------------------ policy questions

    /// The policy's answer for opening `url` in this session, and the URL's origin.
    pub fn navigation_decision(
        &self,
        session_id: Option<Uuid>,
        url: &str,
    ) -> LaiResult<(OriginDecision, String)> {
        let origin = parse_origin(url)
            .map_err(|e| LaiError::browser_op(op_reason::BLOCKED, e.to_string(), JsonMap::new()))?
            .to_string();
        let approved: HashSet<String> = session_id
            .and_then(|id| self.session_map().get(&id).cloned())
            .map(|s| lock(&s).approved.iter().cloned().collect())
            .unwrap_or_default();
        Ok((self.policy().navigation(url, &approved), origin))
    }

    // ------------------------------------------------------------------ page operations

    async fn call(&self, session: &SessionRef, op: &str, args: JsonMap) -> LaiResult<JsonMap> {
        let host = self.ensure_worker().await?;
        let id = lock(session).id;
        let busy = Busy::new(session.clone());
        let mut full = json_map! {"session" => id.to_string()};
        full.extend(args);
        let result = host.call(op, OP_TIMEOUT, full).await;
        drop(busy);
        if let Err(err) = &result {
            if err.reason.as_deref() == Some(op_reason::NO_SESSION) {
                self.session_map().remove(&id);
                self.notify_closed(id, "the browser closed it").await;
            }
        }
        result
    }

    /// Open `url` in the session. A plain page open is a GET that changes nothing, so a transient
    /// failure ([`retryable_navigation_error`]) is retried up to `browser.navigation_retries`
    /// times with a growing pause; the origin policy is checked again before every attempt.
    /// Nothing else is ever retried: not clicks, form submits, typing, uploads or history steps
    /// (going back can re-send a form).
    pub async fn navigate(&self, session_id: Uuid, url: &str) -> LaiResult<(String, String)> {
        let retries = as_int(&self.setting("browser.navigation_retries"))
            .clamp(0, MAX_NAVIGATION_RETRIES) as u32;
        let mut attempt: u32 = 0;
        let result = loop {
            let session = self.get(session_id)?;
            let (decision, origin) = self.navigation_decision(Some(session_id), url)?;
            if decision == OriginDecision::Block {
                return Err(LaiError::browser_op(
                    op_reason::BLOCKED,
                    format!("{origin} is blocked by the browser policy"),
                    json_map! {"origin" => origin},
                ));
            }
            if decision == OriginDecision::Ask {
                return Err(LaiError::browser_op(
                    op_reason::NEEDS_APPROVAL,
                    format!("{origin} is not on the allowed list"),
                    json_map! {"origin" => origin},
                ));
            }
            match self
                .call(&session, "navigate", json_map! {"url" => url})
                .await
            {
                Ok(result) => break (session, result),
                Err(err) if attempt < retries && retryable_navigation_error(&err) => {
                    attempt += 1;
                    let delay = navigation_retry_delay(attempt);
                    log::warn!(
                        target: "lai_core.application.browser",
                        "opening a page failed ({}); retry {attempt} of {retries} in {} ms",
                        err.message,
                        delay.as_millis()
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(mut err) => {
                    if attempt > 0 {
                        err.info
                            .insert("attempts".into(), JsonValue::from(attempt + 1));
                    }
                    return Err(err);
                }
            }
        };
        let (session, result) = result;
        let url = truncate_chars(&get_str(&result, "url"), 4096);
        let title = truncate_chars(&get_str(&result, "title"), 500);
        let mut s = lock(&session);
        s.url = Some(url.clone());
        s.title = Some(title.clone());
        Ok((url, title))
    }

    /// Python defaults: `max_elements=300`, `max_text=20_000`.
    pub async fn snapshot(
        &self,
        session_id: Uuid,
        max_elements: usize,
        max_text: usize,
    ) -> LaiResult<BrowserPage> {
        let session = self.get(session_id)?;
        let raw = self
            .call(
                &session,
                "snapshot",
                json_map! {"max_elements" => max_elements, "max_text" => max_text},
            )
            .await?;
        let mut elements = Vec::new();
        if let Some(JsonValue::Array(items)) = raw.get("elements") {
            for item in items.iter().take(max_elements) {
                let JsonValue::Object(item) = item else {
                    continue;
                };
                let Some(r#ref) = element_ref(item.get("ref")) else {
                    continue;
                };
                let input_type = item.get("input_type");
                let password = input_type == Some(&JsonValue::from("password"));
                elements.push(BrowserElement {
                    r#ref,
                    tag: truncate_chars(&get_str(item, "tag"), 32),
                    role: truncate_chars(&get_str(item, "role"), 32),
                    name: truncate_chars(&get_str(item, "name"), 200),
                    input_type: input_type
                        .filter(|v| truthy(v))
                        .map(|v| truncate_chars(&py_str(v), 32)),
                    value: match item.get("value") {
                        Some(v) if !password && !v.is_null() => {
                            Some(truncate_chars(&py_str(v), 200))
                        }
                        _ => None,
                    },
                    href: item
                        .get("href")
                        .filter(|v| truthy(v))
                        .map(|v| truncate_chars(&py_str(v), 2048)),
                    disabled: get_truthy(item, "disabled"),
                    in_form: get_truthy(item, "in_form"),
                    submits: get_truthy(item, "submits"),
                });
            }
        }
        let url = truncate_chars(&get_str(&raw, "url"), 4096);
        let title = truncate_chars(&get_str(&raw, "title"), 500);
        {
            let mut s = lock(&session);
            s.url = Some(url.clone());
            s.title = Some(title.clone());
        }
        Ok(BrowserPage {
            session_id,
            url,
            origin: truncate_chars(&get_str(&raw, "origin"), 512),
            title,
            text: truncate_chars(&get_str(&raw, "text"), max_text),
            elements,
            truncated: get_truthy(&raw, "truncated"),
            untrusted: Default::default(),
        })
    }

    pub async fn classify(
        &self,
        session_id: Uuid,
        action: &str,
        r#ref: Option<i64>,
        key: Option<&str>,
    ) -> LaiResult<ActionCheck> {
        let session = self.get(session_id)?;
        let raw = self
            .call(
                &session,
                "classify",
                json_map! {
                    "action" => action,
                    "ref" => r#ref.map_or(JsonValue::Null, JsonValue::from),
                    "key" => key.map_or(JsonValue::Null, JsonValue::from),
                },
            )
            .await?;
        let class_text = raw.get("action_class").map(py_str).unwrap_or_default();
        let action_class: ActionClass = class_text.parse().map_err(|_| {
            LaiError::browser(format!(
                "{} is not a valid ActionClass",
                py_repr(&class_text)
            ))
        })?;
        Ok(ActionCheck {
            action_class,
            description: truncate_chars(
                &raw.get("description")
                    .map(py_str)
                    .unwrap_or_else(|| action.to_string()),
                1000,
            ),
            page_origin: truncate_chars(&get_str(&raw, "page_origin"), 512),
            target_origin: raw
                .get("target_origin")
                .filter(|v| truthy(v))
                .map(|v| truncate_chars(&py_str(v), 512)),
        })
    }

    /// Run a page action. `args` are the action's own arguments (`ref`, `text`, `value`, `key`,
    /// `direction`, `file`).
    pub async fn act(
        &self,
        session_id: Uuid,
        action: &str,
        approved_class: ActionClass,
        mut args: JsonMap,
    ) -> LaiResult<JsonMap> {
        let session = self.get(session_id)?;
        if action == "upload" {
            let name = args.get("file").map(py_str).unwrap_or_default();
            let path = self.upload_path(&name)?;
            args.insert("file".into(), path.to_string_lossy().into_owned().into());
        }
        let mut full = json_map! {"action" => action, "approved_class" => approved_class.as_str()};
        full.extend(args);
        let result = self.call(&session, "act", full).await?;
        let url = truncate_chars(&get_str(&result, "url"), 4096);
        {
            let mut s = lock(&session);
            s.url = Some(url.clone());
            s.title = Some(truncate_chars(&get_str(&result, "title"), 500));
        }
        if approved_class.needs_confirm() {
            self.audit_event(
                "browser.confirmed_action",
                AuditOutcome::Success,
                json_map! {
                    "session_id" => session_id.to_string(),
                    "action" => action,
                    "class" => approved_class.as_str(),
                    "origin" => origin_or_blank(&url),
                },
            )
            .await;
        }
        Ok(result)
    }

    /// A file in the uploads folder, by name. No paths, links or hidden files; size-limited.
    pub fn upload_path(&self, name: &str) -> LaiResult<PathBuf> {
        let invalid =
            |message: String| LaiError::browser_op(op_reason::INVALID, message, JsonMap::new());
        if name.is_empty() || name.starts_with('.') || name.contains('/') || name.contains('\0') {
            return Err(invalid(
                "give the name of a file in the uploads folder (no paths)".into(),
            ));
        }
        let folder = resolve(&self.inner.uploads_dir);
        let path = folder.join(name);
        let is_link = std::fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_link || !path.is_file() {
            return Err(invalid(format!(
                "there is no file named {} in the uploads folder",
                py_repr(name)
            )));
        }
        let resolved = resolve(&path);
        if resolved.parent() != Some(folder.as_path()) {
            return Err(invalid("the file is outside the uploads folder".into()));
        }
        let size = std::fs::metadata(&resolved).map(|m| m.len()).unwrap_or(0);
        if size > u64::try_from(self.inner.max_upload_bytes).unwrap_or(0) {
            return Err(invalid("the file is too large to upload".into()));
        }
        Ok(resolved)
    }

    // ------------------------------------------------------------------ housekeeping

    /// Close idle sessions (least recently used first) until at most `keep` are open. Busy
    /// sessions are left to finish, and so are the sessions of agent tasks: a task's page (and its
    /// sign-ins) must not vanish between two of its steps; it closes when the task ends
    /// ([`Self::close_for_task`]) or after `browser.idle_close_seconds`. Returns how many stay open.
    pub async fn shed_sessions(&self, keep: i64) -> i64 {
        let _gate = self.inner.session_gate.lock().await;
        self.shed_sessions_locked(keep).await
    }

    /// [`Self::shed_sessions`] with the session gate already held.
    async fn shed_sessions_locked(&self, keep: i64) -> i64 {
        loop {
            let sessions = self.all_sessions();
            if sessions.len() as i64 <= keep.max(0) {
                return sessions.len() as i64;
            }
            let oldest = sessions
                .iter()
                .map(|s| {
                    let s = lock(s);
                    (s.busy == 0 && s.task_id.is_none(), s.last_used_at, s.id)
                })
                .filter(|(sheddable, _, _)| *sheddable)
                .min_by_key(|(_, last_used, _)| *last_used);
            let Some((_, _, oldest)) = oldest else {
                return sessions.len() as i64;
            };
            self.close_session_locked(oldest, "session limit", "core")
                .await;
        }
    }

    /// Close idle sessions; enforce the session limit (`browser.max_sessions`, which the Resource
    /// Governor may lower) and the memory limit (least recently used first).
    pub async fn housekeeping(&self) {
        let limit = as_int(&self.setting("browser.max_sessions"));
        self.shed_sessions(limit).await;
        let idle_seconds = as_int(&self.setting("browser.idle_close_seconds")) as f64;
        let now = utc_now();
        for session in self.all_sessions() {
            let (busy, last_used, id) = {
                let s = lock(&session);
                (s.busy, s.last_used_at, s.id)
            };
            if busy == 0 && now.seconds_since(&last_used) >= idle_seconds {
                self.close_session(id, "idle", "core").await;
            }
        }
        if let Some(host) = self.host() {
            if !host.alive() {
                self.forget_worker("the browser stopped unexpectedly").await;
                return;
            }
        }
        let memory = self.memory();
        let Some(measured) = memory.measured_bytes else {
            return;
        };
        if measured <= memory.limit_bytes {
            return;
        }
        self.audit_event(
            "browser.memory_limit",
            AuditOutcome::Failure,
            json_map! {"measured_bytes" => measured, "limit_bytes" => memory.limit_bytes},
        )
        .await;
        let mut sessions: Vec<(Timestamp, Uuid)> = self
            .all_sessions()
            .iter()
            .map(|s| {
                let s = lock(s);
                (s.last_used_at, s.id)
            })
            .collect();
        sessions.sort_by_key(|(last_used, _)| *last_used);
        for (_, id) in sessions {
            self.close_session(id, "browser memory limit", "core").await;
            let memory = self.memory();
            match memory.measured_bytes {
                None => return,
                Some(m) if m <= memory.limit_bytes => return,
                _ => {}
            }
        }
        if self.host().is_some() {
            self.stop_worker().await;
        }
    }

    async fn audit_event(&self, event_type: &str, outcome: AuditOutcome, details: JsonMap) {
        // Only scalar details are recorded.
        let details: JsonMap = details
            .into_iter()
            .filter(|(_, v)| !v.is_array() && !v.is_object())
            .collect();
        let _ = self
            .inner
            .audit
            .record(AuditEvent::new(event_type, "browser", outcome).with_details(details))
            .await;
    }
}

async fn housekeeping_loop(manager: Weak<Inner>) {
    loop {
        tokio::time::sleep(Duration::from_secs_f64(HOUSEKEEPING_SECONDS)).await;
        let Some(inner) = manager.upgrade() else {
            return;
        };
        let manager = BrowserManager { inner };
        if manager.host().is_none() && manager.session_map().is_empty() {
            // No browser: sleep until one starts (now and then, see whether the manager is gone).
            let started = manager.inner.started.clone();
            drop(manager);
            let _ = tokio::time::timeout(NO_BROWSER_CHECK, started.notified()).await;
            continue;
        }
        if AssertUnwindSafe(manager.housekeeping())
            .catch_unwind()
            .await
            .is_err()
        {
            log::error!("browser.housekeeping_failed");
        }
    }
}

#[async_trait]
impl Component for BrowserManager {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn start(&self) -> LaiResult<()> {
        self.inner
            .stopping
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let mut housekeeping = self
            .inner
            .housekeeping
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if housekeeping.is_none() {
            *housekeeping = Some(tokio::spawn(housekeeping_loop(Arc::downgrade(&self.inner))));
        }
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        self.inner
            .stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let task = self
            .inner
            .housekeeping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        let ids: Vec<Uuid> = self.session_map().keys().copied().collect();
        for session_id in ids {
            self.close_session(session_id, "core stopping", "core")
                .await;
        }
        self.stop_worker().await;
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        if !self.enabled() {
            return HealthCheck::ok_with("turned off");
        }
        if !self.available() {
            return HealthCheck::ok_with("no Chromium found");
        }
        let running = self.host().is_some_and(|h| h.alive());
        HealthCheck::ok_with(format!(
            "{} session(s), worker {}",
            self.session_map().len(),
            if running { "running" } else { "idle" }
        ))
    }
}

/// Python `Path.resolve()` (non-strict): symlinks resolved as far as the path exists.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) if parent != absolute => resolve(parent).join(name),
        _ => absolute,
    }
}

fn origin_or_blank(url: &str) -> String {
    parse_origin(url).map(|o| o.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_str_of_worker_values() {
        assert_eq!(py_str(&serde_json::json!(null)), "None");
        assert_eq!(py_str(&serde_json::json!(true)), "True");
        assert_eq!(py_str(&serde_json::json!(3)), "3");
        assert_eq!(py_str(&serde_json::json!(1.5)), "1.5");
        assert_eq!(py_str(&serde_json::json!(["a", 1])), "['a', 1]");
        assert_eq!(py_str(&serde_json::json!("x")), "x");
        assert_eq!(element_ref(Some(&serde_json::json!(2.0))), Some(2));
        assert_eq!(element_ref(Some(&serde_json::json!(0))), None);
        assert_eq!(element_ref(Some(&serde_json::json!("7"))), Some(7));
    }
}
