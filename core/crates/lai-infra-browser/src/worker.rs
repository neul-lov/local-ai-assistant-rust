//! Browser worker process: one headless Chromium, one isolated browser context per session.
//!
//! Started by [`crate::host::SubprocessBrowserHost`] as `<program> [prefix...] --event-fd N
//! --executable PATH --profile-dir DIR` (the core binary exposes it as `lai-core browser-worker`).
//! Commands arrive as JSON lines on stdin (`{"id": n, "op": ..., ...}`); results and events are
//! JSON lines on the inherited pipe `N`.
//!
//! Chromium is driven over the DevTools protocol on a **pipe** (`--remote-debugging-pipe`): no
//! TCP port is opened. Chromium keeps its own sandbox. If stdin closes (the core is gone) the
//! worker closes Chromium and exits; if the worker dies, Chromium sees its pipe close and exits.
//!
//! Security, enforced here on every request the page makes (`Fetch` interception):
//!
//! * the origin policy (blocked origins, private-network hosts, top-level pages only from allowed
//!   or user-approved origins, http/https only);
//! * a top-level form submission (a non-GET document request) is refused unless the core approved
//!   a submit / login action that is running right now;
//! * downloads are denied unless the core configured a downloads directory; then they are saved
//!   under a private staging directory by GUID and moved into that directory with a safe name,
//!   within the configured size and time limits ([`crate::downloads`]);
//! * pop-up windows are closed, JavaScript dialogs are dismissed, file choosers are intercepted,
//!   service workers are bypassed.
//!
//! Ops: `configure`, `open`, `close`, `navigate`, `approve_origin`, `snapshot`, `classify`, `act`,
//! `downloads`, `cancel_download`, `set_cookies`, `cookies`, `shutdown`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use lai_contracts::base::JsonMap;
use lai_contracts::browser_policy::{
    is_private_host, is_private_ip, parse_ip, parse_origin, py_repr, OriginPolicy,
};
use lai_contracts::components::browser::{ActionClass, OriginDecision};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, BufReader};
use tokio::process::Child;
use tokio::task::JoinSet;

use crate::cdp::{Cdp, OpError, OpResult, WorkerError, DEFAULT_TIMEOUT};
use crate::login::cookie_param;
use crate::downloads::{self, DownloadConfig, DownloadRecord, DownloadState, Downloads};
use crate::page_scripts as js;
use crate::py::{
    or_value, os_error, py_int, py_repr_value, py_str, py_str_opt, read_record, trunc, truthy,
    Record,
};
use crate::sys;

pub const NAV_TIMEOUT: Duration = Duration::from_secs(20);
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the worker waits for a request hostname to resolve before leaving the request to
/// Chromium (DNS-based SSRF guard, see [`needs_resolution_check`]).
pub const DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest command line read from the core (4 MiB).
pub const MAX_COMMAND: usize = 4 * 1024 * 1024;
const READ_METHODS: [&str; 3] = ["GET", "HEAD", "OPTIONS"];

/// key -> (code, windowsVirtualKeyCode, text); anything else is sent as Backspace's code.
pub fn key_spec(key: &str) -> (&'static str, i64, &'static str) {
    match key {
        "Enter" => ("Enter", 13, "\r"),
        "Tab" => ("Tab", 9, ""),
        "Escape" => ("Escape", 27, ""),
        "ArrowDown" => ("ArrowDown", 40, ""),
        "ArrowUp" => ("ArrowUp", 38, ""),
        "PageDown" => ("PageDown", 34, ""),
        "PageUp" => ("PageUp", 33, ""),
        "Space" => ("Space", 32, " "),
        _ => ("Backspace", 8, ""),
    }
}

/// Chromium's command line (after the executable).
pub fn chromium_flags(executable: &str, profile_dir: &Path) -> Vec<String> {
    let name = Path::new(executable)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut flags: Vec<String> = vec![
        "--remote-debugging-pipe".into(),
        format!("--user-data-dir={}", profile_dir.join("profile").display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--disable-sync".into(),
        "--disable-default-apps".into(),
        "--disable-domain-reliability".into(),
        "--disable-client-side-phishing-detection".into(),
        "--disable-breakpad".into(),
        "--disable-crash-reporter".into(),
        "--metrics-recording-only".into(),
        "--use-mock-keychain".into(),
        "--password-store=basic".into(),
        "--deny-permission-prompts".into(),
        "--mute-audio".into(),
        "--hide-scrollbars".into(),
        "--disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication,\
         DialMediaRouteProvider,InterestFeedContentSuggestions"
            .into(),
        "--window-size=1280,900".into(),
    ];
    if name != "chrome-headless-shell" {
        flags.push("--headless=new".into());
    }
    flags.push("about:blank".into());
    flags
}

/// The worker's command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerArgs {
    pub event_fd: RawFd,
    pub executable: String,
    pub profile_dir: PathBuf,
}

/// Parses `--event-fd N --executable PATH --profile-dir DIR` (also `--flag=value`).
pub fn parse_args(args: &[String]) -> Result<WorkerArgs, String> {
    let mut event_fd = None;
    let mut executable = None;
    let mut profile_dir = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let slot = match flag {
            "--event-fd" => &mut event_fd,
            "--executable" => &mut executable,
            "--profile-dir" => &mut profile_dir,
            other => return Err(format!("unrecognized arguments: {other}")),
        };
        let value = match inline {
            Some(v) => v,
            None => it
                .next()
                .cloned()
                .ok_or_else(|| format!("argument {flag}: expected one argument"))?,
        };
        *slot = Some(value);
    }
    let missing: Vec<&str> = [
        ("--event-fd", event_fd.is_none()),
        ("--executable", executable.is_none()),
        ("--profile-dir", profile_dir.is_none()),
    ]
    .iter()
    .filter(|(_, m)| *m)
    .map(|(f, _)| *f)
    .collect();
    if !missing.is_empty() {
        return Err(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    let event_fd = event_fd.unwrap();
    let event_fd = event_fd.parse::<RawFd>().map_err(|_| {
        format!(
            "argument --event-fd: invalid int value: {}",
            py_repr(&event_fd)
        )
    })?;
    Ok(WorkerArgs {
        event_fd,
        executable: executable.unwrap(),
        profile_dir: PathBuf::from(profile_dir.unwrap()),
    })
}

/// Entry point of the worker process (`lai-core browser-worker <args>`); returns the exit code.
pub fn worker_main(args: &[String]) -> i32 {
    run_worker_process(args, |out, executable, profile_dir| {
        let worker = Arc::new(Worker::new(out, executable, profile_dir));
        Box::pin(async move { worker.serve(tokio::io::stdin()).await })
    })
}

type Serving = std::pin::Pin<Box<dyn std::future::Future<Output = i32>>>;

/// What every browser worker process does around its loop: arguments, the inherited event pipe,
/// the process setup and the runtime.
pub(crate) fn run_worker_process(
    args: &[String],
    serve: impl FnOnce(Box<dyn Write + Send>, String, PathBuf) -> Serving,
) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!(
                "usage: lai-browser-worker [-h] --event-fd EVENT_FD --executable EXECUTABLE \
                 --profile-dir PROFILE_DIR\nlai-browser-worker: error: {message}"
            );
            return 2;
        }
    };
    // Chromium must not inherit our event pipe.
    if let Err(err) = sys::set_cloexec(parsed.event_fd) {
        eprintln!("lai-browser-worker: error: bad --event-fd: {err}");
        return 2;
    }
    sys::worker_process_setup();
    let out = match sys::file_from_inherited_fd(parsed.event_fd) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("lai-browser-worker: error: bad --event-fd: {err}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("worker: could not start the runtime: {err}");
            return 1;
        }
    };
    let code = {
        let _entered = runtime.enter();
        runtime.block_on(serve(
            Box::new(out),
            parsed.executable,
            parsed.profile_dir,
        ))
    };
    runtime.shutdown_timeout(Duration::from_millis(200));
    code
}

// ============================================================================== sessions

type EscalationKey = (String, Option<i64>, Option<String>);

#[derive(Debug, Default)]
pub(crate) struct SessionState {
    pub approved: HashSet<String>,
    /// Set while an approved submit / login action runs: lets its POST navigation through.
    pub allow_post: bool,
    /// The last top-level navigation the policy refused: (url, decision).
    pub refused: Option<(String, String)>,
    pub world: Option<i64>,
    /// Data-sending requests (POST, PUT, ...) the page tried while no submission was approved.
    pub blocked_writes: Vec<String>,
    /// Actions that turned out to send data: (action, ref, key) -> the class they need next time.
    pub escalated: HashMap<EscalationKey, ActionClass>,
}

pub(crate) struct Session {
    id: String,
    context_id: String,
    target_id: String,
    cdp_session: String,
    frame_id: String,
    lock: tokio::sync::Mutex<()>,
    state: Mutex<SessionState>,
}

impl Session {
    fn approved(&self) -> HashSet<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .approved
            .clone()
    }
}

// ============================================================================== pure policy parts

/// `origin` of a URL, or its scheme (`data:`), or `""`.
pub(crate) fn origin_of(url: &str) -> String {
    match parse_origin(url) {
        Ok(origin) => origin.to_string(),
        Err(_) if !url.is_empty() => format!("{}:", url.split(':').next().unwrap_or("")),
        Err(_) => String::new(),
    }
}

/// `self._origin_of(str(value or "")) or None`.
fn origin_or_none(value: Option<&Value>) -> Option<String> {
    let text = if truthy(value) {
        py_str_opt(value)
    } else {
        String::new()
    };
    Some(origin_of(&text)).filter(|o| !o.is_empty())
}

fn opt_str_value(value: Option<String>) -> Value {
    value.map(Value::String).unwrap_or(Value::Null)
}

/// Whether a paused request may continue; records refusals and blocked writes on the session.
pub(crate) fn decide_request(
    policy: &OriginPolicy,
    state: &mut SessionState,
    frame_id: &str,
    params: &Value,
    url: &str,
    method: &str,
) -> bool {
    let approved = state.approved.clone();
    let top = params.get("resourceType") == Some(&json!("Document"))
        && params.get("frameId") == Some(&json!(frame_id));
    if top {
        let decision = policy.navigation(url, &approved);
        let allowed = decision == OriginDecision::Allow;
        if allowed && method != "GET" && !state.allow_post {
            state.refused = Some((url.to_string(), "unapproved_submission".to_string()));
            return false;
        }
        if !allowed {
            state.refused = Some((url.to_string(), decision.as_str().to_string()));
        }
        allowed
    } else {
        let allowed = policy.subresource(url, &approved) == OriginDecision::Allow;
        if allowed && !READ_METHODS.contains(&method) && !state.allow_post {
            // fetch/XHR/beacon that sends data: only during an approved submission.
            if state.blocked_writes.len() < 20 {
                state
                    .blocked_writes
                    .push(format!("{method} {}", origin_of(url)));
            }
            return false;
        }
        allowed
    }
}

/// Whether a request hostname must be resolved and checked against private addresses. Only
/// names are checked: literal IPs and local names (`localhost`, `*.local`, `*.internal`, ...)
/// are classified by the origin policy itself (a private one only loads when named explicitly).
pub(crate) fn needs_resolution_check(host: &str) -> bool {
    !is_private_host(host) && parse_ip(host).is_none()
}

/// Whether a resolved address list may be connected to: non-empty and every address public.
pub(crate) fn addresses_are_public(addrs: &[std::net::SocketAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|addr| !is_private_ip(addr.ip()))
}

/// The error for a navigation the policy refused.
pub(crate) fn refusal_error(url: &str, reason: &str) -> WorkerError {
    let origin = origin_of(url);
    match reason {
        "ask" => WorkerError::new(
            "NEEDS_APPROVAL",
            format!("{origin} is not on the allowed list"),
        )
        .detail("origin", origin.clone())
        .detail("url", trunc(url, 2048)),
        "unapproved_submission" => WorkerError::new(
            "BLOCKED",
            "the page tried to submit a form without your approval",
        )
        .detail("origin", origin),
        _ => WorkerError::new(
            "BLOCKED",
            format!("{origin} is blocked by the browser policy"),
        )
        .detail("origin", origin),
    }
}

fn check(class: ActionClass, description: String, page_origin: &str) -> JsonMap {
    let mut map = JsonMap::new();
    map.insert("action_class".into(), json!(class.as_str()));
    map.insert("description".into(), json!(description));
    map.insert("page_origin".into(), json!(page_origin));
    map
}

fn check_with_target(
    class: ActionClass,
    description: String,
    page_origin: &str,
    target: Option<String>,
) -> JsonMap {
    let mut map = check(class, description, page_origin);
    map.insert("target_origin".into(), opt_str_value(target));
    map
}

/// Classifies `action` from what the page says about the element (`DESCRIBE`).
pub(crate) fn classify_with_info(
    action: &str,
    r#ref: Option<i64>,
    key: Option<&str>,
    page_origin: &str,
    info: &JsonMap,
) -> Result<JsonMap, WorkerError> {
    let ref_text = r#ref.map_or("None".to_string(), |r| r.to_string());
    if action == "press" {
        let tag = info.get("tag");
        let form_tag = tag == Some(&json!("input")) || tag == Some(&json!("select"));
        if key == Some("Enter")
            && truthy(info.get("focused"))
            && truthy(info.get("in_form"))
            && form_tag
        {
            let class = if truthy(info.get("form_has_password")) {
                ActionClass::Login
            } else {
                ActionClass::Submit
            };
            return Ok(check_with_target(
                class,
                format!(
                    "press Enter in {} (submits the form)",
                    py_repr_value(or_value(info.get("name"), tag))
                ),
                page_origin,
                origin_or_none(info.get("form_action")),
            ));
        }
        return Ok(check(
            ActionClass::Interact,
            format!("press {}", key.unwrap_or("None")),
            page_origin,
        ));
    }
    let label = py_repr_value(or_value(info.get("name"), info.get("tag")));
    let target = origin_or_none(info.get("form_action"));
    match action {
        "upload" => {
            if !truthy(info.get("file")) {
                return Err(WorkerError::new(
                    "INVALID",
                    format!("element {ref_text} is not a file input"),
                ));
            }
            Ok(check_with_target(
                ActionClass::Upload,
                format!("upload a file into {label}"),
                page_origin,
                target,
            ))
        }
        "type" => {
            if truthy(info.get("password")) {
                return Ok(check_with_target(
                    ActionClass::Login,
                    format!("type a password into {label}"),
                    page_origin,
                    target,
                ));
            }
            Ok(check(
                ActionClass::Interact,
                format!("type into {label}"),
                page_origin,
            ))
        }
        "click" => {
            if truthy(info.get("submits")) {
                let class = if truthy(info.get("form_has_password")) {
                    ActionClass::Login
                } else {
                    ActionClass::Submit
                };
                let kind = if class == ActionClass::Login {
                    "login form"
                } else {
                    "form"
                };
                let to = target.clone().unwrap_or_else(|| "None".to_string());
                return Ok(check_with_target(
                    class,
                    format!("click {label} (submits the {kind} to {to})"),
                    page_origin,
                    target,
                ));
            }
            if truthy(info.get("link")) {
                let link = Some(origin_of(&py_str_opt(info.get("link")))).filter(|o| !o.is_empty());
                return Ok(check_with_target(
                    ActionClass::Navigate,
                    format!("follow link {label}"),
                    page_origin,
                    link,
                ));
            }
            Ok(check(
                ActionClass::Interact,
                format!("click {label}"),
                page_origin,
            ))
        }
        "select" => Ok(check(
            ActionClass::Interact,
            format!("choose an option in {label}"),
            page_origin,
        )),
        _ => Err(WorkerError::new(
            "INVALID",
            format!("unknown action {}", py_repr(action)),
        )),
    }
}

/// `ref` of a command: an integer or absent.
pub(crate) fn opt_int(value: Option<&Value>) -> Result<Option<i64>, WorkerError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_i64().is_some() => Ok(n.as_i64()),
        Some(_) => Err(WorkerError::new("INVALID", "ref must be an integer")),
    }
}

fn required<'a>(map: &'a JsonMap, key: &str) -> OpResult<&'a Value> {
    map.get(key)
        .ok_or_else(|| OpError::Other(format!("KeyError: {}", py_repr(key))))
}

fn required_in<'a>(value: &'a Value, key: &str) -> OpResult<&'a Value> {
    value
        .get(key)
        .ok_or_else(|| OpError::Other(format!("KeyError: {}", py_repr(key))))
}

fn int_arg(cmd: &JsonMap, key: &str, default: i64) -> OpResult<i64> {
    match cmd.get(key) {
        None => Ok(default),
        Some(v) => py_int(v).ok_or_else(|| OpError::Other(format!("bad integer for {key}"))),
    }
}

fn str_arg(cmd: &JsonMap, key: &str, default: &str) -> String {
    py_str(cmd.get(key).unwrap_or(&Value::String(default.to_string())))
}

// ============================================================================== the worker

pub(crate) enum StartFailure {
    Io(io::Error, Option<String>),
    Op(OpError),
}

impl From<OpError> for StartFailure {
    fn from(err: OpError) -> Self {
        StartFailure::Op(err)
    }
}

impl StartFailure {
    /// `f"{type(exc).__name__}: {exc}"`.
    fn text(&self) -> String {
        match self {
            StartFailure::Io(err, path) => {
                let (name, text) = os_error(err, path.as_deref());
                format!("{name}: {text}")
            }
            StartFailure::Op(OpError::Worker(e)) => format!("WorkerError: {}", e.message),
            StartFailure::Op(OpError::Timeout) => "TimeoutError: ".to_string(),
            StartFailure::Op(OpError::Other(m)) => format!("Exception: {m}"),
        }
    }
}

/// Start Chromium with `flags`, driven over a pipe: the child, our write end and our read end.
pub(crate) fn spawn_chromium(
    executable: &str,
    flags: Vec<String>,
    profile_dir: &Path,
) -> Result<
    (
        Child,
        tokio::net::unix::pipe::Sender,
        tokio::net::unix::pipe::Receiver,
    ),
    StartFailure,
> {
    let io = |e: io::Error| StartFailure::Io(e, None);
    let (to_chrome_w, to_chrome_r) = tokio::net::unix::pipe::pipe().map_err(io)?;
    let (from_chrome_w, from_chrome_r) = tokio::net::unix::pipe::pipe().map_err(io)?;
    // The child's ends move above fd 64 (close-on-exec) and are dup2'ed onto 3 and 4 in the
    // child. Every other descriptor of ours is close-on-exec (the event fd is made so in
    // worker_main), so Chromium inherits only stdio and its two pipe ends.
    let child_read = {
        let fd = to_chrome_r.into_blocking_fd().map_err(io)?;
        sys::dup_cloexec_above(&fd, 64).map_err(io)?
    };
    let child_write = {
        let fd = from_chrome_w.into_blocking_fd().map_err(io)?;
        sys::dup_cloexec_above(&fd, 64).map_err(io)?
    };
    let tmp = profile_dir.join("tmp");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| StartFailure::Io(e, Some(tmp.display().to_string())))?;
    let home = std::env::var("HOME").unwrap_or_else(|_| profile_dir.display().to_string());
    let lang = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".to_string());
    let stdout = io::stderr().as_fd().try_clone_to_owned().map_err(io)?;
    let mut cmd = tokio::process::Command::new(executable);
    cmd.args(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::inherit())
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", &tmp)
        .env("LANG", lang)
        .kill_on_drop(false);
    sys::spawn_with_cdp_fds(&mut cmd, child_read.as_raw_fd(), child_write.as_raw_fd());
    let spawned = cmd.spawn();
    drop(child_read);
    drop(child_write);
    let child = spawned.map_err(|e| StartFailure::Io(e, Some(executable.to_string())))?;
    Ok((child, to_chrome_w, from_chrome_r))
}

pub(crate) fn start_failure_text(err: &StartFailure) -> String {
    err.text()
}

pub(crate) struct Worker {
    out: Mutex<Box<dyn Write + Send>>,
    executable: String,
    profile_dir: PathBuf,
    policy: Mutex<OriginPolicy>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    by_cdp_session: Mutex<HashMap<String, Arc<Session>>>,
    chrome: tokio::sync::Mutex<Option<Child>>,
    cdp: Mutex<Option<Arc<Cdp>>>,
    stopping: AtomicBool,
    /// Exit the process (code 3) when Chromium dies; off for in-process tests.
    exit_on_browser_loss: bool,
    /// `None`: downloads are denied (the default until the core configures a directory).
    download_config: Mutex<Option<DownloadConfig>>,
    downloads: Mutex<Downloads>,
}

async fn quiet(fut: impl std::future::Future<Output = OpResult<()>>) {
    match fut.await {
        Ok(()) => {}
        Err(OpError::Worker(e)) => eprintln!("worker: {}", e.message),
        Err(other) => eprintln!("worker: event handler failed: {other:?}"),
    }
}

impl Worker {
    pub(crate) fn new(
        out: Box<dyn Write + Send>,
        executable: String,
        profile_dir: PathBuf,
    ) -> Self {
        Self {
            out: Mutex::new(out),
            executable,
            profile_dir,
            policy: Mutex::new(OriginPolicy::default()),
            sessions: Mutex::new(HashMap::new()),
            by_cdp_session: Mutex::new(HashMap::new()),
            chrome: tokio::sync::Mutex::new(None),
            cdp: Mutex::new(None),
            stopping: AtomicBool::new(false),
            exit_on_browser_loss: true,
            download_config: Mutex::new(None),
            downloads: Mutex::new(Downloads::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests(out: Box<dyn Write + Send>) -> Self {
        let mut worker = Self::new(out, "chromium".into(), PathBuf::from("/nonexistent"));
        worker.exit_on_browser_loss = false;
        worker
    }

    pub(crate) fn emit(&self, event: Value) {
        let mut line = serde_json::to_vec(&event).unwrap_or_default();
        line.push(b'\n');
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.write_all(&line);
        let _ = out.flush();
    }

    fn cdp(&self) -> OpResult<Arc<Cdp>> {
        match self.cdp.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(cdp) if !cdp.is_closed() => Ok(cdp.clone()),
            _ => Err(WorkerError::new("BROWSER_ERROR", "the browser is not running").into()),
        }
    }

    fn policy(&self) -> OriginPolicy {
        self.policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // ------------------------------------------------------------------ Chromium

    /// Installs the event handlers on `cdp` and makes it the worker's connection.
    pub(crate) fn attach_cdp(self: &Arc<Self>, cdp: Arc<Cdp>) {
        let weak = Arc::downgrade(self);
        let spawn_handler = |weak: Weak<Self>, which: u8| -> crate::cdp::Handler {
            Arc::new(move |params: Value, session: Option<String>| {
                let Some(worker) = weak.upgrade() else { return };
                tokio::spawn(async move {
                    match which {
                        0 => quiet(worker.on_request(params, session)).await,
                        1 => quiet(worker.on_target_created(params)).await,
                        3 => quiet(worker.on_download_begin(params)).await,
                        4 => quiet(worker.on_download_progress(params)).await,
                        _ => quiet(worker.on_dialog(session)).await,
                    }
                });
            })
        };
        cdp.on("Fetch.requestPaused", spawn_handler(weak.clone(), 0));
        cdp.on("Target.targetCreated", spawn_handler(weak.clone(), 1));
        cdp.on(
            "Page.javascriptDialogOpening",
            spawn_handler(weak.clone(), 2),
        );
        cdp.on("Page.fileChooserOpened", Arc::new(|_, _| {}));
        cdp.on("Browser.downloadWillBegin", spawn_handler(weak.clone(), 3));
        cdp.on("Browser.downloadProgress", spawn_handler(weak.clone(), 4));
        cdp.on(
            "Page.frameNavigated",
            Arc::new(move |params, session| {
                if let Some(worker) = weak.upgrade() {
                    worker.on_frame_navigated(&params, session.as_deref());
                }
            }),
        );
        *self.cdp.lock().unwrap_or_else(|e| e.into_inner()) = Some(cdp);
    }

    /// Runs the CDP read loop; when Chromium goes away unexpectedly the worker exits (code 3).
    pub(crate) fn watch_cdp(
        self: &Arc<Self>,
        cdp: Arc<Cdp>,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            cdp.read_loop(reader).await;
            if let Some(worker) = weak.upgrade() {
                if !worker.stopping.load(Ordering::SeqCst) {
                    // Chromium died (crash, out of memory): every session is gone. The core restarts us.
                    worker.emit(json!({"ev": "browser_exited"}));
                    if worker.exit_on_browser_loss {
                        std::process::exit(3);
                    }
                }
            }
        });
    }

    async fn start_chromium(self: &Arc<Self>) -> Result<JsonMap, StartFailure> {
        let (child, to_chrome_w, from_chrome_r) = spawn_chromium(
            &self.executable,
            chromium_flags(&self.executable, &self.profile_dir),
            &self.profile_dir,
        )?;
        let chromium_pid = child.id();
        *self.chrome.lock().await = Some(child);
        let cdp = Cdp::new(to_chrome_w);
        self.attach_cdp(cdp.clone());
        self.watch_cdp(cdp.clone(), from_chrome_r);
        let version = cdp
            .send("Browser.getVersion", Value::Null, None, DEFAULT_TIMEOUT)
            .await?;
        cdp.send(
            "Target.setDiscoverTargets",
            json!({"discover": true}),
            None,
            DEFAULT_TIMEOUT,
        )
        .await?;
        let mut info = JsonMap::new();
        info.insert(
            "product".into(),
            version.get("product").cloned().unwrap_or(Value::Null),
        );
        info.insert("chromium_pid".into(), json!(chromium_pid));
        Ok(info)
    }

    async fn stop_chromium(&self) {
        let cdp = self.cdp.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(cdp) = &cdp {
            if !cdp.is_closed() {
                let _ = cdp
                    .send("Browser.close", Value::Null, None, Duration::from_secs(5))
                    .await;
            }
            cdp.close_writer().await;
        }
        let child = self.chrome.lock().await.take();
        if let Some(mut child) = child {
            if matches!(child.try_wait(), Ok(None))
                && tokio::time::timeout(Duration::from_secs(5), child.wait())
                    .await
                    .is_err()
            {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            }
        }
    }

    // ------------------------------------------------------------------ CDP events

    async fn on_request(
        self: Arc<Self>,
        params: Value,
        cdp_session: Option<String>,
    ) -> OpResult<()> {
        let request_id = required_in(&params, "requestId")?.clone();
        let session = self
            .by_cdp_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(cdp_session.as_deref().unwrap_or(""))
            .cloned();
        let request = params.get("request").cloned().unwrap_or_else(|| json!({}));
        let url = py_str(request.get("url").unwrap_or(&json!("")));
        let method = py_str(request.get("method").unwrap_or(&json!("GET"))).to_uppercase();
        let mut allowed = match &session {
            None => false,
            Some(session) => {
                let policy = self.policy();
                let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                decide_request(
                    &policy,
                    &mut state,
                    &session.frame_id,
                    &params,
                    &url,
                    &method,
                )
            }
        };
        // DNS-based SSRF guard: a public-looking hostname must not resolve to a private address
        // (for example a name that points at 127.0.0.1, the LAN or a cloud metadata endpoint).
        if allowed && self.blocked_by_resolution(&url).await {
            allowed = false;
            if let Some(session) = &session {
                let top = params.get("resourceType") == Some(&json!("Document"))
                    && params.get("frameId") == Some(&json!(session.frame_id));
                if top {
                    let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.refused.is_none() {
                        state.refused = Some((url.clone(), "block".to_string()));
                    }
                }
            }
        }
        let cdp = self.cdp()?;
        if allowed {
            cdp.send(
                "Fetch.continueRequest",
                json!({"requestId": request_id}),
                cdp_session.as_deref(),
                DEFAULT_TIMEOUT,
            )
            .await?;
        } else {
            cdp.send(
                "Fetch.failRequest",
                json!({"requestId": request_id, "errorReason": "BlockedByClient"}),
                cdp_session.as_deref(),
                DEFAULT_TIMEOUT,
            )
            .await?;
        }
        Ok(())
    }

    /// Whether `url`'s hostname resolves to a private address (DNS-based SSRF guard). When the
    /// name does not resolve at all the request is left to Chromium, which cannot connect to it
    /// either; when any answer is loopback/private/link-local/shared/reserved it is blocked.
    async fn blocked_by_resolution(&self, url: &str) -> bool {
        let Ok(origin) = parse_origin(url) else {
            return false;
        };
        if !needs_resolution_check(&origin.host) {
            return false;
        }
        let target = (origin.host.as_str(), origin.port);
        let resolved = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host(target)).await;
        match resolved {
            Ok(Ok(addrs)) => {
                let addrs: Vec<std::net::SocketAddr> = addrs.collect();
                !addrs.is_empty() && !addresses_are_public(&addrs)
            }
            _ => false,
        }
    }

    async fn on_target_created(self: Arc<Self>, params: Value) -> OpResult<()> {
        let info = params
            .get("targetInfo")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let kind = info.get("type");
        if kind != Some(&json!("page")) && kind != Some(&json!("other")) {
            return Ok(());
        }
        let (ours, contexts): (HashSet<String>, HashSet<String>) = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            (
                sessions.values().map(|s| s.target_id.clone()).collect(),
                sessions.values().map(|s| s.context_id.clone()).collect(),
            )
        };
        let target = info.get("targetId").and_then(Value::as_str);
        let context = info.get("browserContextId").and_then(Value::as_str);
        let foreign = !target.is_some_and(|t| ours.contains(t));
        if foreign && context.is_some_and(|c| contexts.contains(c)) {
            // A pop-up or new window opened by a page: never let it run.
            let target_id = required_in(&info, "targetId")?.clone();
            let closed = match self.cdp() {
                Ok(cdp) => {
                    cdp.send(
                        "Target.closeTarget",
                        json!({"targetId": target_id}),
                        None,
                        DEFAULT_TIMEOUT,
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            match closed {
                Ok(_) | Err(OpError::Worker(_)) => {}
                Err(other) => return Err(other),
            }
        }
        Ok(())
    }

    async fn on_dialog(self: Arc<Self>, cdp_session: Option<String>) -> OpResult<()> {
        self.cdp()?
            .send(
                "Page.handleJavaScriptDialog",
                json!({"accept": false}),
                cdp_session.as_deref(),
                DEFAULT_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    fn on_frame_navigated(&self, params: &Value, cdp_session: Option<&str>) {
        let session = self
            .by_cdp_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(cdp_session.unwrap_or(""))
            .cloned();
        let frame_id = params.get("frame").and_then(|f| f.get("id"));
        if let Some(session) = session {
            if frame_id == Some(&json!(session.frame_id)) {
                let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                state.world = None; // a new document: a new isolated world (and ref table)
                state.escalated.clear();
            }
        }
    }

    // ------------------------------------------------------------------ sessions

    fn session(&self, cmd: &JsonMap) -> OpResult<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&py_str_opt(cmd.get("session")))
            .cloned()
            .ok_or_else(|| WorkerError::new("NO_SESSION", "this browser session is closed").into())
    }

    async fn op_configure(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let list = |key: &str| -> Vec<String> {
            match cmd.get(key) {
                Some(Value::Array(items)) => items.iter().map(py_str).collect(),
                _ => Vec::new(),
            }
        };
        *self.policy.lock().unwrap_or_else(|e| e.into_inner()) =
            OriginPolicy::from_lists(&list("allowed"), &list("blocked"));
        if cmd.contains_key("downloads") {
            let config = DownloadConfig::from_value(cmd.get("downloads"));
            let changed = *self
                .download_config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                != config;
            *self
                .download_config
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = config;
            if changed {
                // Open sessions follow the new setting at once.
                let sessions: Vec<Arc<Session>> = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect();
                if let Ok(cdp) = self.cdp() {
                    for session in sessions {
                        self.apply_download_behavior(&cdp, &session.context_id)
                            .await?;
                    }
                }
            }
        }
        Ok(JsonMap::new())
    }

    // ------------------------------------------------------------------ downloads

    /// The session's private staging directory (inside the throw-away profile).
    fn staging_dir(&self, context_id: &str) -> PathBuf {
        let safe: String = context_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        self.profile_dir.join("downloads").join(safe)
    }

    /// Deny downloads, or let Chromium save them by GUID in the context's staging directory.
    async fn apply_download_behavior(&self, cdp: &Cdp, context_id: &str) -> OpResult<()> {
        let enabled = self
            .download_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let params = if enabled {
            let dir = self.staging_dir(context_id);
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(|e| OpError::Other(format!("staging directory: {e}")))?;
            json!({"behavior": "allowAndName", "browserContextId": context_id,
                   "downloadPath": dir.display().to_string(), "eventsEnabled": true})
        } else {
            json!({"behavior": "deny", "browserContextId": context_id})
        };
        cdp.send("Browser.setDownloadBehavior", params, None, DEFAULT_TIMEOUT)
            .await?;
        Ok(())
    }

    fn session_for_frame(&self, frame_id: &str) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .find(|s| s.frame_id == frame_id)
            .cloned()
    }

    fn remove_staging(&self, record: &DownloadRecord) {
        let dir = self.staging_dir(&record.context_id);
        for name in [record.guid.clone(), format!("{}.crdownload", record.guid)] {
            if !name.contains('/') && !name.starts_with('.') {
                let _ = std::fs::remove_file(dir.join(name));
            }
        }
    }

    /// Stop a download that is still running and drop its partial file.
    async fn cancel_download(&self, guid: &str, reason: &str) {
        let record = {
            let mut downloads = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
            let Some(record) = downloads.records.get_mut(guid) else {
                return;
            };
            if record.state != DownloadState::InProgress {
                return;
            }
            record.state = DownloadState::Cancelled;
            record.error = Some(reason.to_string());
            record.clone()
        };
        if let Ok(cdp) = self.cdp() {
            let _ = cdp
                .send(
                    "Browser.cancelDownload",
                    json!({"guid": guid, "browserContextId": record.context_id}),
                    None,
                    DEFAULT_TIMEOUT,
                )
                .await;
        }
        self.remove_staging(&record);
    }

    async fn on_download_begin(self: Arc<Self>, params: Value) -> OpResult<()> {
        let guid = py_str_opt(params.get("guid"));
        let url = py_str_opt(params.get("url"));
        let frame = py_str_opt(params.get("frameId"));
        if guid.is_empty() || guid.contains('/') || guid.starts_with('.') {
            return Ok(());
        }
        let config = self
            .download_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let session = self.session_for_frame(&frame);
        let mut record = DownloadRecord {
            guid: guid.clone(),
            session: session.as_ref().map(|s| s.id.clone()).unwrap_or_default(),
            context_id: session
                .as_ref()
                .map(|s| s.context_id.clone())
                .unwrap_or_default(),
            url: trunc(&url, 2048),
            suggested: trunc(&py_str_opt(params.get("suggestedFilename")), 1000),
            state: DownloadState::InProgress,
            received_bytes: 0,
            total_bytes: 0,
            name: None,
            error: None,
            started: std::time::Instant::now(),
        };
        // Only a download from a page of one of our sessions, from an origin the policy allows.
        // (The request itself was already checked, including the DNS SSRF guard, by the Fetch
        // interception; this is the backstop for anything that reaches a download directly.)
        let refused = match (&session, &config) {
            (_, None) => Some("downloads are turned off"),
            (None, _) => Some("the download did not come from a session's page"),
            (Some(session), Some(_)) => (self.policy().navigation(&url, &session.approved())
                != OriginDecision::Allow)
                .then_some("the download's origin is not allowed"),
        };
        if let Some(reason) = refused {
            record.state = DownloadState::InProgress;
            self.downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(record);
            self.cancel_download(&guid, reason).await;
            return Ok(());
        }
        self.downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(record);
        let timeout = config.map_or(1, |c| c.timeout_seconds);
        let weak = Arc::downgrade(&self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(timeout)).await;
            if let Some(worker) = weak.upgrade() {
                worker.cancel_download(&guid, "timed out").await;
            }
        });
        Ok(())
    }

    async fn on_download_progress(self: Arc<Self>, params: Value) -> OpResult<()> {
        let guid = py_str_opt(params.get("guid"));
        let state = py_str_opt(params.get("state"));
        let received = params
            .get("receivedBytes")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let total = params
            .get("totalBytes")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let config = self
            .download_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let record = {
            let mut downloads = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
            let Some(record) = downloads.records.get_mut(&guid) else {
                return Ok(());
            };
            record.received_bytes = received.max(0.0) as u64;
            record.total_bytes = total.max(0.0) as u64;
            record.clone()
        };
        if record.state != DownloadState::InProgress {
            // Already cancelled by us: make sure nothing is left behind.
            if state != "inProgress" {
                self.remove_staging(&record);
            }
            return Ok(());
        }
        let Some(config) = config else {
            self.cancel_download(&guid, "downloads are turned off")
                .await;
            return Ok(());
        };
        match state.as_str() {
            "inProgress" => {
                if record.received_bytes > config.max_bytes || record.total_bytes > config.max_bytes
                {
                    self.cancel_download(&guid, "larger than the download size limit")
                        .await;
                }
            }
            "completed" => {
                let staging = self.staging_dir(&record.context_id).join(&record.guid);
                let saved =
                    downloads::finalize(&staging, &config.dir, &record.suggested, config.max_bytes);
                let mut downloads = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(r) = downloads.records.get_mut(&guid) {
                    match saved {
                        Ok(name) => {
                            r.state = DownloadState::Completed;
                            r.name = Some(name);
                        }
                        Err(err) => {
                            r.state = DownloadState::Failed;
                            r.error = Some(format!("could not be saved: {err}"));
                        }
                    }
                }
            }
            _ => {
                // "canceled": Chromium stopped it (network error, page gone).
                {
                    let mut downloads = self.downloads.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(r) = downloads.records.get_mut(&guid) {
                        r.state = DownloadState::Failed;
                        r.error = Some("interrupted".into());
                    }
                }
                self.remove_staging(&record);
            }
        }
        Ok(())
    }

    /// The session's first download that began at or after `since` (waits briefly for Chromium's
    /// event, which can arrive just after the aborted navigation's answer).
    async fn download_since(&self, session: &str, since: std::time::Instant) -> Option<Value> {
        for _ in 0..20 {
            let found = self
                .downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .for_session(session)
                .into_iter()
                .find(|r| r.started >= since)
                .map(DownloadRecord::to_value);
            if found.is_some() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        None
    }

    async fn op_downloads(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = py_str(required(cmd, "session")?);
        let list: Vec<Value> = self
            .downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .for_session(&session)
            .into_iter()
            .map(DownloadRecord::to_value)
            .collect();
        Ok(json_map(json!({
            "downloads": list,
            "enabled": self.download_config.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
        })))
    }

    async fn op_cancel_download(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = py_str(required(cmd, "session")?);
        let guid = py_str(required(cmd, "download")?);
        let owned = self
            .downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records
            .get(&guid)
            .is_some_and(|r| r.session == session);
        if !owned {
            return Err(WorkerError::new("INVALID", "no such download in this session").into());
        }
        self.cancel_download(&guid, "cancelled").await;
        let state = self
            .downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records
            .get(&guid)
            .map_or("cancelled", |r| r.state.as_str());
        Ok(json_map(json!({"state": state})))
    }

    async fn op_open(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let sid = py_str(required(cmd, "session")?);
        if self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&sid)
        {
            return Err(WorkerError::new("CONFLICT", "the session is already open").into());
        }
        let cdp = self.cdp()?;
        let created = cdp
            .send(
                "Target.createBrowserContext",
                json!({"disposeOnDetach": true}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        let context = py_str(required(&created, "browserContextId")?);
        let opened = self.open_in_context(&cdp, &sid, &context).await;
        if let Err(err) = opened {
            if let Some(session) = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&sid)
            {
                self.by_cdp_session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&session.cdp_session);
            }
            let _ = cdp
                .send(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": context}),
                    None,
                    DEFAULT_TIMEOUT,
                )
                .await;
            return Err(err);
        }
        Ok(JsonMap::new())
    }

    async fn open_in_context(&self, cdp: &Cdp, sid: &str, context: &str) -> OpResult<()> {
        self.apply_download_behavior(cdp, context).await?;
        let target = cdp
            .send(
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": context}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        let target = py_str(required(&target, "targetId")?);
        let attached = cdp
            .send(
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        let cdp_session = py_str(required(&attached, "sessionId")?);
        let tree = cdp
            .send(
                "Page.getFrameTree",
                Value::Null,
                Some(&cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let frame = required(&tree, "frameTree")
            .and_then(|t| required_in(t, "frame"))
            .and_then(|f| required_in(f, "id"))?;
        let session = Arc::new(Session {
            id: sid.to_string(),
            context_id: context.to_string(),
            target_id: target,
            cdp_session: cdp_session.clone(),
            frame_id: py_str(frame),
            lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(SessionState::default()),
        });
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.to_string(), session.clone());
        self.by_cdp_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cdp_session.clone(), session);
        let s = Some(cdp_session.as_str());
        cdp.send(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
            s,
            DEFAULT_TIMEOUT,
        )
        .await?;
        cdp.send("Page.enable", Value::Null, s, DEFAULT_TIMEOUT)
            .await?;
        cdp.send(
            "Page.setInterceptFileChooserDialog",
            json!({"enabled": true}),
            s,
            DEFAULT_TIMEOUT,
        )
        .await?;
        cdp.send("Network.enable", Value::Null, s, DEFAULT_TIMEOUT)
            .await?;
        cdp.send(
            "Network.setBypassServiceWorker",
            json!({"bypass": true}),
            s,
            DEFAULT_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    async fn op_close(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&py_str_opt(cmd.get("session")));
        let Some(session) = session else {
            return Ok(json_map(json!({"closed": false})));
        };
        // Downloads still running end with the session; their partial files go with it.
        let running = self
            .downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_progress(Some(&session.id));
        for record in running {
            self.cancel_download(&record.guid, "the session was closed")
                .await;
        }
        let _ = std::fs::remove_dir_all(self.staging_dir(&session.context_id));
        self.by_cdp_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.cdp_session);
        if let Ok(cdp) = self.cdp() {
            let _ = cdp
                .send(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": session.context_id}),
                    None,
                    Duration::from_secs(10),
                )
                .await;
        }
        Ok(json_map(json!({"closed": true})))
    }

    async fn op_approve_origin(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let origin = parse_origin(&py_str(required(cmd, "origin")?))
            .map_err(|e| WorkerError::new("BLOCKED", e.to_string()))?
            .to_string();
        session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .approved
            .insert(origin.clone());
        Ok(json_map(json!({"origin": origin})))
    }

    /// Puts the cookies of a saved sign-in into this session's private context only.
    async fn op_set_cookies(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let cookies: Vec<Value> = match cmd.get("cookies") {
            Some(Value::Array(items)) => items.iter().filter_map(cookie_param).collect(),
            _ => return Err(WorkerError::new("INVALID", "cookies must be a list").into()),
        };
        self.cdp()?
            .send(
                "Storage.setCookies",
                json!({"cookies": cookies, "browserContextId": session.context_id}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        Ok(json_map(json!({"set": cookies.len()})))
    }

    /// The session's cookies, for the core only (to keep a saved sign-in fresh). Never part of
    /// what a tool returns.
    async fn op_cookies(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let got = self
            .cdp()?
            .send(
                "Storage.getCookies",
                json!({"browserContextId": session.context_id}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        Ok(json_map(
            json!({"cookies": got.get("cookies").cloned().unwrap_or_else(|| json!([]))}),
        ))
    }

    // ------------------------------------------------------------------ page helpers

    async fn world(&self, session: &Session) -> OpResult<i64> {
        if let Some(world) = session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .world
        {
            return Ok(world);
        }
        let created = self
            .cdp()?
            .send(
                "Page.createIsolatedWorld",
                json!({"frameId": session.frame_id, "worldName": js::WORLD_NAME, "grantUniveralAccess": false}),
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let world = py_int(required(&created, "executionContextId")?)
            .ok_or_else(|| OpError::Other("bad executionContextId".into()))?;
        session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .world = Some(world);
        self.eval_in(session, js::PRELUDE, world, true).await?;
        Ok(world)
    }

    async fn eval_in(
        &self,
        session: &Session,
        expression: &str,
        context: i64,
        by_value: bool,
    ) -> OpResult<Value> {
        let result = self
            .cdp()?
            .send(
                "Runtime.evaluate",
                json!({"expression": expression, "contextId": context, "returnByValue": by_value, "awaitPromise": true}),
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await;
        let result = match result {
            Err(OpError::Worker(e)) if e.message.to_lowercase().contains("context") => {
                session
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .world = None; // the document changed under us
                return Err(
                    WorkerError::new("STALE_REF", "the page changed; take a new snapshot").into(),
                );
            }
            other => other?,
        };
        if let Some(details) = result.get("exceptionDetails") {
            let text = py_str(details.get("text").unwrap_or(&json!("script error")));
            return Err(WorkerError::new(
                "BROWSER_ERROR",
                format!("page script failed: {}", trunc(&text, 300)),
            )
            .into());
        }
        let remote = result.get("result").cloned().unwrap_or_else(|| json!({}));
        Ok(if by_value {
            remote.get("value").cloned().unwrap_or(Value::Null)
        } else {
            remote
        })
    }

    async fn eval(&self, session: &Session, expression: &str, by_value: bool) -> OpResult<Value> {
        let world = self.world(session).await?;
        self.eval_in(session, expression, world, by_value).await
    }

    async fn call_fn(
        &self,
        session: &Session,
        function: &str,
        args: Vec<Value>,
    ) -> OpResult<Value> {
        let args = serde_json::to_string(&args).map_err(|e| OpError::Other(e.to_string()))?;
        self.eval(session, &format!("({function})(...{args})"), true)
            .await
    }

    /// Waits until the current document has loaded (or the time is up).
    async fn settle(&self, session: &Session, timeout: Duration) -> OpResult<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        tokio::time::sleep(Duration::from_millis(150)).await;
        while tokio::time::Instant::now() < deadline {
            let state = match self.eval(session, js::READY_STATE, true).await {
                Ok(state) => state,
                Err(OpError::Worker(_)) => Value::Null,
                Err(other) => return Err(other),
            };
            if state == json!("complete") {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    async fn history(&self, session: &Session) -> OpResult<(Vec<Value>, i64)> {
        let history = self
            .cdp()?
            .send(
                "Page.getNavigationHistory",
                Value::Null,
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let entries = match required(&history, "entries")? {
            Value::Array(items) => items.clone(),
            _ => return Err(OpError::Other("entries is not a list".into())),
        };
        let index = py_int(required(&history, "currentIndex")?)
            .ok_or_else(|| OpError::Other("bad currentIndex".into()))?;
        Ok((entries, index))
    }

    async fn location(&self, session: &Session) -> OpResult<JsonMap> {
        let (entries, index) = self.history(session).await?;
        let entry = usize::try_from(index)
            .ok()
            .and_then(|i| entries.get(i))
            .ok_or_else(|| OpError::Other("IndexError: list index out of range".into()))?;
        let mut map = JsonMap::new();
        map.insert(
            "url".into(),
            json!(trunc(&py_str(entry.get("url").unwrap_or(&json!(""))), 4096)),
        );
        map.insert(
            "title".into(),
            json!(trunc(
                &py_str(entry.get("title").unwrap_or(&json!(""))),
                500
            )),
        );
        Ok(map)
    }

    fn take_refusal(&self, session: &Session) -> Option<(String, String)> {
        session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refused
            .take()
    }

    fn raise_refusal(&self, session: &Session) -> OpResult<()> {
        match self.take_refusal(session) {
            Some((url, reason)) => Err(refusal_error(&url, &reason).into()),
            None => Ok(()),
        }
    }

    // ------------------------------------------------------------------ navigation and reading

    async fn op_navigate(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let url = py_str(required(cmd, "url")?);
        let decision = self.policy().navigation(&url, &session.approved());
        if decision != OriginDecision::Allow {
            return Err(refusal_error(&url, decision.as_str()).into());
        }
        let _guard = session.lock.lock().await;
        session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refused = None;
        let started = std::time::Instant::now();
        let result = self
            .cdp()?
            .send(
                "Page.navigate",
                json!({"url": url}),
                Some(&session.cdp_session),
                NAV_TIMEOUT,
            )
            .await?;
        self.raise_refusal(&session)?;
        if let Some(error) = result.get("errorText").filter(|e| truthy(Some(e))) {
            let error = trunc(&py_str(error), 200);
            // A link to a file: Chromium aborts the page load and starts a download instead.
            if error == "net::ERR_ABORTED" {
                if let Some(download) = self.download_since(&session.id, started).await {
                    let mut location = self.location(&session).await?;
                    location.insert("download".into(), download);
                    return Ok(location);
                }
            }
            return Err(WorkerError::new(
                "BROWSER_ERROR",
                format!("the page could not be opened: {error}"),
            )
            // Chromium's network error name (`net::ERR_...`): the core retries transient ones.
            .detail("net_error", error)
            .into());
        }
        self.settle(&session, SETTLE_TIMEOUT).await?;
        self.raise_refusal(&session)?; // e.g. a redirect to an unapproved origin
        self.location(&session).await
    }

    async fn op_snapshot(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let max_elements = int_arg(cmd, "max_elements", 300)?;
        let max_text = int_arg(cmd, "max_text", 20000)?;
        let page = {
            let _guard = session.lock.lock().await;
            self.call_fn(
                &session,
                js::SNAPSHOT,
                vec![json!(max_elements), json!(max_text)],
            )
            .await?
        };
        let Value::Object(mut page) = page else {
            return Err(WorkerError::new("BROWSER_ERROR", "the page could not be read").into());
        };
        let origin = origin_of(&py_str(page.get("url").unwrap_or(&json!(""))));
        page.insert("origin".into(), json!(origin));
        Ok(page)
    }

    // ------------------------------------------------------------------ classification

    async fn describe(&self, session: &Session, r#ref: Option<i64>) -> OpResult<JsonMap> {
        let info = self
            .call_fn(session, js::DESCRIBE, vec![json!(r#ref)])
            .await?;
        let Value::Object(info) = info else {
            return Err(WorkerError::new("BROWSER_ERROR", "the element could not be read").into());
        };
        if truthy(info.get("stale")) {
            return Err(stale(r#ref).into());
        }
        Ok(info)
    }

    async fn classify(
        &self,
        session: &Session,
        action: &str,
        r#ref: Option<i64>,
        key: Option<&str>,
    ) -> OpResult<JsonMap> {
        let location = self.location(session).await?;
        let page_origin = origin_of(&py_str_opt(location.get("url")));
        let escalated = session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .escalated
            .get(&(action.to_string(), r#ref, key.map(str::to_string)))
            .copied();
        if let Some(class) = escalated {
            let what = match r#ref {
                Some(r) if r != 0 => format!("element {r}"),
                _ => key.unwrap_or("None").to_string(),
            };
            return Ok(check_with_target(
                class,
                format!("{action} {what} (the page sends data when you do this)"),
                &page_origin,
                Some(page_origin.clone()),
            ));
        }
        if matches!(action, "snapshot" | "scroll" | "back") {
            return Ok(check(ActionClass::Read, action.to_string(), &page_origin));
        }
        let info = if action == "press" {
            self.describe(session, None).await?
        } else {
            self.describe(session, r#ref).await?
        };
        Ok(classify_with_info(action, r#ref, key, &page_origin, &info)?)
    }

    async fn op_classify(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let _guard = session.lock.lock().await;
        let action = py_str(required(cmd, "action")?);
        let r#ref = opt_int(cmd.get("ref"))?;
        let key = cmd.get("key").and_then(Value::as_str);
        self.classify(&session, &action, r#ref, key).await
    }

    // ------------------------------------------------------------------ actions

    async fn op_act(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let session = self.session(cmd)?;
        let action = py_str(required(cmd, "action")?);
        let r#ref = opt_int(cmd.get("ref"))?;
        let key_raw = cmd.get("key");
        let key = key_raw.and_then(Value::as_str).map(str::to_string);
        let approved = ActionClass::from_str(&str_arg(cmd, "approved_class", "read"))
            .map_err(|e| OpError::Other(format!("ValueError: {e}")))?;
        let _guard = session.lock.lock().await;
        let check = self
            .classify(&session, &action, r#ref, key.as_deref())
            .await?;
        let actual = ActionClass::from_str(&py_str_opt(check.get("action_class")))
            .map_err(OpError::Other)?;
        if actual.needs_confirm() && actual != approved {
            // The page changed between the approval and now (or nobody asked): never act unasked.
            return Err(WorkerError::new(
                "NEEDS_CONFIRM",
                format!(
                    "this action needs your approval: {}",
                    py_str_opt(check.get("description"))
                ),
            )
            .detail("action_class", actual.as_str())
            .into());
        }
        {
            let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
            state.refused = None;
            state.blocked_writes.clear();
            state.allow_post = matches!(actual, ActionClass::Submit | ActionClass::Login);
        }
        let done = self.perform(&session, &action, r#ref, key_raw, cmd).await;
        let done = match done {
            Ok(()) => self.settle(&session, SETTLE_TIMEOUT).await,
            Err(e) => Err(e),
        };
        session
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow_post = false;
        done?;
        self.raise_refusal(&session)?;
        let sent = {
            let mut state = session.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.blocked_writes.is_empty()
                && matches!(actual, ActionClass::Interact | ActionClass::Navigate)
            {
                // The click (or key) made the page send data: from now on this action is a submission.
                state
                    .escalated
                    .insert((action.clone(), r#ref, key.clone()), ActionClass::Submit);
                let unique: BTreeSet<String> = state.blocked_writes.drain(..).collect();
                Some(unique.into_iter().take(5).collect::<Vec<_>>().join(", "))
            } else {
                state.blocked_writes.clear();
                None
            }
        };
        if let Some(sent) = sent {
            return Err(WorkerError::new(
                "NEEDS_CONFIRM",
                format!(
                    "the page tried to send data ({sent}); it was stopped. \
                     Repeating this action needs the user's approval"
                ),
            )
            .detail("action_class", "submit")
            .into());
        }
        let mut result = self.location(&session).await?;
        result.insert("action_class".into(), json!(actual.as_str()));
        Ok(result)
    }

    async fn perform(
        &self,
        session: &Session,
        action: &str,
        r#ref: Option<i64>,
        key: Option<&Value>,
        cmd: &JsonMap,
    ) -> OpResult<()> {
        match action {
            "click" => self.click(session, r#ref).await,
            "type" => {
                self.type_text(session, r#ref, &str_arg(cmd, "text", ""))
                    .await
            }
            "press" => self.press(session, &py_str_opt(key)).await,
            "select" => {
                self.select(session, r#ref, &str_arg(cmd, "value", ""))
                    .await
            }
            "upload" => {
                let file = py_str(required(cmd, "file")?);
                self.upload(session, r#ref, &file).await
            }
            "scroll" => self
                .call_fn(
                    session,
                    js::SCROLL,
                    vec![json!(str_arg(cmd, "direction", "down"))],
                )
                .await
                .map(|_| ()),
            "back" => self.back(session).await,
            _ => Err(
                WorkerError::new("INVALID", format!("unknown action {}", py_repr(action))).into(),
            ),
        }
    }

    async fn click(&self, session: &Session, r#ref: Option<i64>) -> OpResult<()> {
        let Some(r) = r#ref else {
            return Err(WorkerError::new("INVALID", "click needs a ref").into());
        };
        let point = self
            .call_fn(session, js::CLICK_POINT, vec![json!(r)])
            .await?;
        if let Some(reason) = script_error(&point) {
            let message = match reason.as_str() {
                "stale" => format!("element {r} is no longer on the page; take a new snapshot"),
                "covered" => format!("element {r} is covered by something else on the page"),
                "hidden" => format!("element {r} is not visible"),
                "disabled" => format!("element {r} is disabled"),
                _ => "cannot click".to_string(),
            };
            return Err(WorkerError::new(code_for(&reason), message).into());
        }
        let coord = |k: &str| {
            point
                .get(k)
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .ok_or_else(|| OpError::Other(format!("KeyError: {}", py_repr(k))))
        };
        let (x, y) = (coord("x")?, coord("y")?);
        let cdp = self.cdp()?;
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let mut params = json!({"type": kind, "x": x, "y": y});
            if kind != "mouseMoved" {
                params["button"] = json!("left");
                params["clickCount"] = json!(1);
            }
            cdp.send(
                "Input.dispatchMouseEvent",
                params,
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        }
        Ok(())
    }

    async fn type_text(&self, session: &Session, r#ref: Option<i64>, text: &str) -> OpResult<()> {
        let Some(r) = r#ref else {
            return Err(WorkerError::new("INVALID", "type needs a ref").into());
        };
        let focus = self
            .call_fn(session, js::FOCUS_FOR_TYPING, vec![json!(r)])
            .await?;
        if let Some(reason) = script_error(&focus) {
            return Err(WorkerError::new(
                code_for(&reason),
                format!("cannot type into element {r} ({reason})"),
            )
            .into());
        }
        if text.is_empty() {
            self.press(session, "Backspace").await
        } else {
            self.cdp()?
                .send(
                    "Input.insertText",
                    json!({"text": text}),
                    Some(&session.cdp_session),
                    DEFAULT_TIMEOUT,
                )
                .await?;
            Ok(())
        }
    }

    async fn press(&self, session: &Session, key: &str) -> OpResult<()> {
        let (code, vk, text) = key_spec(key);
        let mut down =
            json!({"type": "keyDown", "key": key, "code": code, "windowsVirtualKeyCode": vk});
        if !text.is_empty() {
            down["text"] = json!(text);
        }
        let cdp = self.cdp()?;
        cdp.send(
            "Input.dispatchKeyEvent",
            down,
            Some(&session.cdp_session),
            DEFAULT_TIMEOUT,
        )
        .await?;
        cdp.send(
            "Input.dispatchKeyEvent",
            json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk}),
            Some(&session.cdp_session),
            DEFAULT_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    async fn select(&self, session: &Session, r#ref: Option<i64>, value: &str) -> OpResult<()> {
        let result = self
            .call_fn(session, js::SELECT_OPTION, vec![json!(r#ref), json!(value)])
            .await?;
        if let Some(reason) = script_error(&result) {
            if reason == "no_option" {
                let options = match result.get("options") {
                    Some(Value::Array(items)) => {
                        items.iter().map(py_str).collect::<Vec<_>>().join(", ")
                    }
                    _ => String::new(),
                };
                return Err(WorkerError::new(
                    "INVALID",
                    trunc(
                        &format!("no option {}; options: {options}", py_repr(value)),
                        500,
                    ),
                )
                .into());
            }
            return Err(WorkerError::new(
                code_for(&reason),
                format!("cannot choose an option ({reason})"),
            )
            .into());
        }
        Ok(())
    }

    async fn upload(&self, session: &Session, r#ref: Option<i64>, file: &str) -> OpResult<()> {
        let handle = self
            .eval(
                session,
                &format!("({})({})", js::ELEMENT, json!(r#ref)),
                false,
            )
            .await?;
        let object_id = handle.get("objectId").filter(|v| truthy(Some(v))).cloned();
        let Some(object_id) = object_id else {
            return Err(stale(r#ref).into());
        };
        self.cdp()?
            .send(
                "DOM.setFileInputFiles",
                json!({"files": [file], "objectId": object_id}),
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    async fn back(&self, session: &Session) -> OpResult<()> {
        let (entries, index) = self.history(session).await?;
        if index <= 0 {
            return Err(WorkerError::new("INVALID", "there is no previous page").into());
        }
        let entry = usize::try_from(index - 1)
            .ok()
            .and_then(|i| entries.get(i))
            .ok_or_else(|| OpError::Other("IndexError: list index out of range".into()))?;
        let url = py_str(entry.get("url").unwrap_or(&json!("")));
        if self.policy().navigation(&url, &session.approved()) != OriginDecision::Allow {
            return Err(
                WorkerError::new("BLOCKED", "the previous page is no longer allowed").into(),
            );
        }
        let entry_id = required_in(entry, "id")?.clone();
        self.cdp()?
            .send(
                "Page.navigateToHistoryEntry",
                json!({"entryId": entry_id}),
                Some(&session.cdp_session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------------ loop

    pub(crate) async fn handle(self: Arc<Self>, cmd: JsonMap) {
        let cmd_id = cmd.get("id").cloned().unwrap_or(Value::Null);
        let op = py_str_opt(cmd.get("op"));
        let result = match op.as_str() {
            "configure" => self.op_configure(&cmd).await,
            "open" => self.op_open(&cmd).await,
            "close" => self.op_close(&cmd).await,
            "navigate" => self.op_navigate(&cmd).await,
            "approve_origin" => self.op_approve_origin(&cmd).await,
            "snapshot" => self.op_snapshot(&cmd).await,
            "classify" => self.op_classify(&cmd).await,
            "act" => self.op_act(&cmd).await,
            "downloads" => self.op_downloads(&cmd).await,
            "cancel_download" => self.op_cancel_download(&cmd).await,
            "set_cookies" => self.op_set_cookies(&cmd).await,
            "cookies" => self.op_cookies(&cmd).await,
            _ => Err(WorkerError::new("INVALID", format!("unknown op {}", py_repr(&op))).into()),
        };
        let event = match result {
            Ok(result) => json!({"ev": "result", "id": cmd_id, "result": result}),
            Err(OpError::Worker(e)) => json!({
                "ev": "error", "id": cmd_id, "code": e.code,
                "message": trunc(&e.message, 1000), "details": e.details,
            }),
            Err(OpError::Timeout) => json!({
                "ev": "error", "id": cmd_id, "code": "TIMEOUT",
                "message": format!("{op} timed out"), "details": {},
            }),
            Err(OpError::Other(message)) => {
                eprintln!("worker: {op} failed: {message}");
                json!({
                    "ev": "error", "id": cmd_id, "code": "BROWSER_ERROR",
                    "message": format!("{op} failed"), "details": {},
                })
            }
        };
        self.emit(event);
    }

    /// Starts Chromium, says hello, then serves commands from `input` until it closes or a
    /// `shutdown` arrives. Returns the exit code.
    pub(crate) async fn serve(self: Arc<Self>, input: impl AsyncRead + Unpin) -> i32 {
        match self.start_chromium().await {
            Ok(info) => {
                let mut hello = json_map(json!({"ev": "hello", "pid": std::process::id()}));
                hello.extend(info);
                self.emit(Value::Object(hello));
            }
            Err(err) => {
                self.emit(json!({"ev": "hello_failed", "error": trunc(&err.text(), 500)}));
                self.stop_chromium().await;
                return 2;
            }
        }
        let mut reader = BufReader::new(input);
        let mut tasks = JoinSet::new();
        let mut code = 0;
        loop {
            let (line, last) = match read_record(&mut reader, b'\n', MAX_COMMAND).await {
                Ok(Record::Data(line)) => (line, false),
                Ok(Record::Eof { partial }) if !partial.is_empty() => (partial, true),
                Ok(Record::Eof { .. }) | Err(_) => break, // the core is gone
                Ok(Record::TooLong) => {
                    eprintln!("worker: a command line is too long");
                    code = 1;
                    break;
                }
            };
            if let Ok(Value::Object(cmd)) = serde_json::from_slice::<Value>(&line) {
                if cmd.get("op") == Some(&json!("shutdown")) {
                    break;
                }
                tasks.spawn(self.clone().handle(cmd));
                while tasks.try_join_next().is_some() {}
            }
            if last {
                break;
            }
        }
        self.stopping.store(true, Ordering::SeqCst);
        tasks.abort_all();
        self.stop_chromium().await;
        self.emit(json!({"ev": "bye"}));
        code
    }
}

fn json_map(value: Value) -> JsonMap {
    match value {
        Value::Object(map) => map,
        _ => JsonMap::new(),
    }
}

fn stale(r#ref: Option<i64>) -> WorkerError {
    let r = r#ref.map_or("None".to_string(), |r| r.to_string());
    WorkerError::new(
        "STALE_REF",
        format!("element {r} is no longer on the page; take a new snapshot"),
    )
}

/// The `error` a page script returned (`"unknown"` when the result is not an object).
fn script_error(result: &Value) -> Option<String> {
    match result {
        Value::Object(map) => map.get("error").map(py_str),
        _ => Some("unknown".to_string()),
    }
}

fn code_for(reason: &str) -> &'static str {
    if reason == "stale" {
        "STALE_REF"
    } else {
        "INVALID"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Sink {
        fn events(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    fn info(value: Value) -> JsonMap {
        json_map(value)
    }

    #[test]
    fn flags_match_the_python_worker() {
        let flags = chromium_flags("/x/Chromium", Path::new("/p"));
        assert_eq!(flags[0], "--remote-debugging-pipe");
        assert_eq!(flags[1], "--user-data-dir=/p/profile");
        assert!(flags.contains(&"--disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication,DialMediaRouteProvider,InterestFeedContentSuggestions".to_string()));
        assert_eq!(&flags[flags.len() - 2..], ["--headless=new", "about:blank"]);
        assert_eq!(flags.len(), 23);
        let shell = chromium_flags("/c/chrome-headless-shell", Path::new("/p"));
        assert!(!shell.iter().any(|f| f.starts_with("--headless")));
        assert_eq!(shell.last().unwrap(), "about:blank");
    }

    #[test]
    fn keys() {
        assert_eq!(key_spec("Enter"), ("Enter", 13, "\r"));
        assert_eq!(key_spec("Space"), ("Space", 32, " "));
        assert_eq!(key_spec("Backspace"), ("Backspace", 8, ""));
        assert_eq!(key_spec("F5"), ("Backspace", 8, ""));
    }

    #[test]
    fn arguments() {
        let args: Vec<String> = ["--event-fd", "7", "--executable=/c", "--profile-dir", "/p"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            parse_args(&args).unwrap(),
            WorkerArgs {
                event_fd: 7,
                executable: "/c".into(),
                profile_dir: "/p".into()
            }
        );
        let err = parse_args(&["--event-fd".to_string(), "x".to_string()]).unwrap_err();
        assert!(
            err.contains("required: --executable, --profile-dir"),
            "{err}"
        );
        assert!(parse_args(&["--bogus".to_string()]).is_err());
    }

    #[test]
    fn refs_must_be_integers() {
        assert_eq!(opt_int(None).unwrap(), None);
        assert_eq!(opt_int(Some(&json!(4))).unwrap(), Some(4));
        for bad in [json!("1"), json!(true), json!(1.5)] {
            assert_eq!(
                opt_int(Some(&bad)).unwrap_err().message,
                "ref must be an integer"
            );
        }
    }

    #[test]
    fn origins_and_refusals() {
        assert_eq!(origin_of("https://a.example/x?y"), "https://a.example");
        assert_eq!(origin_of("data:text/html,hi"), "data:");
        assert_eq!(origin_of(""), "");
        let e = refusal_error("https://new.example/p", "ask");
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                "NEEDS_APPROVAL",
                "https://new.example is not on the allowed list"
            )
        );
        assert_eq!(e.details["url"], "https://new.example/p");
        let e = refusal_error("https://a.example/post", "unapproved_submission");
        assert_eq!(
            e.message,
            "the page tried to submit a form without your approval"
        );
        let e = refusal_error("http://10.0.0.1/", "block");
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                "BLOCKED",
                "http://10.0.0.1 is blocked by the browser policy"
            )
        );
    }

    #[test]
    fn requests_follow_the_origin_policy() {
        let policy = OriginPolicy::from_lists(&["https://a.example"], &["https://bad.example"]);
        let mut st = SessionState::default();
        let doc = |url: &str| json!({"resourceType": "Document", "frameId": "F", "request": {"url": url}});
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &doc("https://a.example/"),
            "https://a.example/",
            "GET"
        ));
        assert!(st.refused.is_none());
        // a form POST without an approved submission
        assert!(!decide_request(
            &policy,
            &mut st,
            "F",
            &doc("https://a.example/post"),
            "https://a.example/post",
            "POST"
        ));
        assert_eq!(st.refused.take().unwrap().1, "unapproved_submission");
        st.allow_post = true;
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &doc("https://a.example/post"),
            "https://a.example/post",
            "POST"
        ));
        st.allow_post = false;
        // unknown origin: ask; blocked origin; private host
        assert!(!decide_request(
            &policy,
            &mut st,
            "F",
            &doc("https://new.example/"),
            "https://new.example/",
            "GET"
        ));
        assert_eq!(st.refused.take().unwrap().1, "ask");
        assert!(!decide_request(
            &policy,
            &mut st,
            "F",
            &doc("http://127.0.0.1:1/"),
            "http://127.0.0.1:1/",
            "GET"
        ));
        assert_eq!(st.refused.take().unwrap().1, "block");
        st.approved.insert("https://new.example".into());
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &doc("https://new.example/"),
            "https://new.example/",
            "GET"
        ));
        // a sub-frame document is a sub-resource
        let frame = json!({"resourceType": "Document", "frameId": "OTHER"});
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &frame,
            "https://cdn.example/f",
            "GET"
        ));
        assert!(st.refused.is_none());
        // sub-resources: reads from anywhere not blocked, writes only during an approved submission
        let xhr = json!({"resourceType": "XHR", "frameId": "F"});
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &xhr,
            "https://cdn.example/a.js",
            "GET"
        ));
        assert!(!decide_request(
            &policy,
            &mut st,
            "F",
            &xhr,
            "https://bad.example/a.js",
            "GET"
        ));
        assert!(!decide_request(
            &policy,
            &mut st,
            "F",
            &xhr,
            "https://a.example/api",
            "POST"
        ));
        assert_eq!(st.blocked_writes, vec!["POST https://a.example"]);
        for _ in 0..30 {
            decide_request(&policy, &mut st, "F", &xhr, "https://a.example/api", "PUT");
        }
        assert_eq!(st.blocked_writes.len(), 20);
        st.allow_post = true;
        assert!(decide_request(
            &policy,
            &mut st,
            "F",
            &xhr,
            "https://a.example/api",
            "POST"
        ));
    }

    #[test]
    fn hostnames_are_checked_against_private_resolutions() {
        // Names (not literal IPs, not local names) are resolved and their addresses checked.
        for host in ["example.com", "cdn.example.org", "a.b.c.d"] {
            assert!(needs_resolution_check(host), "{host}");
        }
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "::1",
            "100.64.0.1",
            "localhost",
            "printer.local",
            "db.internal",
            "router",
        ] {
            assert!(!needs_resolution_check(host), "{host}");
        }
        let addrs = |list: &[&str]| -> Vec<std::net::SocketAddr> {
            list.iter().map(|s| s.parse().unwrap()).collect()
        };
        assert!(addresses_are_public(&addrs(&[
            "93.184.216.34:443",
            "[2606:4700::1111]:443"
        ])));
        assert!(!addresses_are_public(&addrs(&[
            "93.184.216.34:443",
            "127.0.0.1:443"
        ])));
        assert!(!addresses_are_public(&addrs(&["10.0.0.5:80"])));
        assert!(!addresses_are_public(&addrs(&["100.64.0.7:443"])));
        assert!(!addresses_are_public(&addrs(&["169.254.169.254:80"])));
        assert!(!addresses_are_public(&addrs(&["[fe80::1]:443"])));
        assert!(!addresses_are_public(&addrs(&[])));
    }

    #[test]
    fn classification_from_the_live_element() {
        let o = "https://a.example";
        let c = classify_with_info("click", Some(3), None, o, &info(json!({"tag": "button", "name": "Send", "submits": true, "form_action": "https://b.example/post"}))).unwrap();
        assert_eq!(
            Value::Object(c),
            json!({"action_class": "submit", "description": "click 'Send' (submits the form to https://b.example)", "page_origin": o, "target_origin": "https://b.example"})
        );
        let c = classify_with_info(
            "click",
            Some(3),
            None,
            o,
            &info(json!({"tag": "button", "name": "", "submits": true, "form_has_password": true})),
        )
        .unwrap();
        assert_eq!(c["action_class"], "login");
        assert_eq!(
            c["description"],
            "click 'button' (submits the login form to None)"
        );
        assert_eq!(c["target_origin"], Value::Null);
        let c = classify_with_info(
            "click",
            Some(1),
            None,
            o,
            &info(json!({"tag": "a", "name": "Next", "link": "https://c.example/two"})),
        )
        .unwrap();
        assert_eq!(
            Value::Object(c),
            json!({"action_class": "navigate", "description": "follow link 'Next'", "page_origin": o, "target_origin": "https://c.example"})
        );
        let c =
            classify_with_info("click", Some(1), None, o, &info(json!({"tag": "div"}))).unwrap();
        assert_eq!(
            Value::Object(c),
            json!({"action_class": "interact", "description": "click 'div'", "page_origin": o})
        );
        let c = classify_with_info(
            "type",
            Some(2),
            None,
            o,
            &info(json!({"tag": "input", "name": "Password", "password": true})),
        )
        .unwrap();
        assert_eq!(c["action_class"], "login");
        assert_eq!(c["description"], "type a password into 'Password'");
        assert!(c.contains_key("target_origin"));
        let c = classify_with_info(
            "type",
            Some(2),
            None,
            o,
            &info(json!({"tag": "input", "name": "Query"})),
        )
        .unwrap();
        assert_eq!(c["description"], "type into 'Query'");
        assert!(!c.contains_key("target_origin"));
        let e = classify_with_info("upload", Some(2), None, o, &info(json!({"tag": "input"})))
            .unwrap_err();
        assert_eq!(e.message, "element 2 is not a file input");
        let c = classify_with_info(
            "upload",
            Some(2),
            None,
            o,
            &info(json!({"tag": "input", "name": "Doc", "file": true})),
        )
        .unwrap();
        assert_eq!(c["action_class"], "upload");
        let c = classify_with_info(
            "press",
            None,
            Some("Enter"),
            o,
            &info(json!({"focused": true, "in_form": true, "tag": "input", "name": "q"})),
        )
        .unwrap();
        assert_eq!(c["description"], "press Enter in 'q' (submits the form)");
        assert_eq!(c["action_class"], "submit");
        let c = classify_with_info(
            "press",
            None,
            Some("Tab"),
            o,
            &info(json!({"focused": true, "in_form": true, "tag": "input"})),
        )
        .unwrap();
        assert_eq!(
            Value::Object(c),
            json!({"action_class": "interact", "description": "press Tab", "page_origin": o})
        );
        let c =
            classify_with_info("press", None, None, o, &info(json!({"focused": false}))).unwrap();
        assert_eq!(c["description"], "press None");
        let c = classify_with_info(
            "select",
            Some(5),
            None,
            o,
            &info(json!({"tag": "select", "name": "Size"})),
        )
        .unwrap();
        assert_eq!(c["description"], "choose an option in 'Size'");
        let e =
            classify_with_info("hover", Some(5), None, o, &info(json!({"tag": "a"}))).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("INVALID", "unknown action 'hover'")
        );
    }

    #[tokio::test]
    async fn commands_without_a_browser_get_error_events() {
        let sink = Sink::default();
        let worker = Arc::new(Worker::for_tests(Box::new(sink.clone())));
        worker
            .clone()
            .handle(json_map(json!({"id": 1, "op": "fly"})))
            .await;
        worker
            .clone()
            .handle(json_map(
                json!({"id": 2, "op": "snapshot", "session": "nope"}),
            ))
            .await;
        worker
            .clone()
            .handle(json_map(json!({"id": 3, "op": "open", "session": "s"})))
            .await;
        worker
            .clone()
            .handle(json_map(json!({"id": 4, "op": "open"})))
            .await;
        worker
            .clone()
            .handle(json_map(json!({"id": 5, "op": "close", "session": "s"})))
            .await;
        worker.clone().handle(json_map(json!({"id": 6, "op": "configure", "allowed": ["https://a.example"], "blocked": []}))).await;
        worker.clone().handle(json_map(json!({"op": "fly"}))).await;
        let ev = sink.events();
        assert_eq!(
            ev[0],
            json!({"ev": "error", "id": 1, "code": "INVALID", "message": "unknown op 'fly'", "details": {}})
        );
        assert_eq!(ev[1]["code"], "NO_SESSION");
        assert_eq!(ev[1]["message"], "this browser session is closed");
        assert_eq!(ev[2]["code"], "BROWSER_ERROR");
        assert_eq!(ev[2]["message"], "the browser is not running");
        assert_eq!(
            ev[3],
            json!({"ev": "error", "id": 4, "code": "BROWSER_ERROR", "message": "open failed", "details": {}})
        );
        assert_eq!(
            ev[4],
            json!({"ev": "result", "id": 5, "result": {"closed": false}})
        );
        assert_eq!(ev[5], json!({"ev": "result", "id": 6, "result": {}}));
        assert_eq!(ev[6]["id"], Value::Null);
        assert_eq!(
            worker
                .policy()
                .navigation("https://a.example/", &HashSet::new()),
            OriginDecision::Allow
        );
    }

    /// The worker against a scripted Chromium on an in-memory pipe: opening a session sends the
    /// expected CDP commands, and a lost browser is reported.
    #[tokio::test]
    async fn open_session_over_a_fake_cdp_peer() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let sink = Sink::default();
        let worker = Arc::new(Worker::for_tests(Box::new(sink.clone())));
        let (to_chrome, chrome_in) = tokio::io::duplex(1 << 20);
        let (mut chrome_out, from_chrome) = tokio::io::duplex(1 << 20);
        let cdp = Cdp::new(to_chrome);
        worker.attach_cdp(cdp.clone());
        worker.watch_cdp(cdp, from_chrome);
        let task = tokio::spawn(
            worker
                .clone()
                .handle(json_map(json!({"id": 9, "op": "open", "session": "S"}))),
        );
        let mut chrome_in = tokio::io::BufReader::new(chrome_in);
        let mut methods = Vec::new();
        loop {
            let mut buf = Vec::new();
            chrome_in.read_until(0, &mut buf).await.unwrap();
            buf.pop();
            let msg: Value = serde_json::from_slice(&buf).unwrap();
            let method = msg["method"].as_str().unwrap().to_string();
            let result = match method.as_str() {
                "Target.createBrowserContext" => json!({"browserContextId": "C1"}),
                "Target.createTarget" => json!({"targetId": "T1"}),
                "Target.attachToTarget" => json!({"sessionId": "CS1"}),
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "F1"}}}),
                _ => json!({}),
            };
            if method != "Target.createBrowserContext"
                && method != "Browser.setDownloadBehavior"
                && method != "Target.createTarget"
                && method != "Target.attachToTarget"
            {
                assert_eq!(msg["sessionId"], "CS1", "{method}");
            }
            methods.push(method.clone());
            let answer = json!({"id": msg["id"], "result": result});
            chrome_out
                .write_all(format!("{answer}\0").as_bytes())
                .await
                .unwrap();
            if method == "Network.setBypassServiceWorker" {
                break;
            }
        }
        task.await.unwrap();
        assert_eq!(
            methods,
            [
                "Target.createBrowserContext",
                "Browser.setDownloadBehavior",
                "Target.createTarget",
                "Target.attachToTarget",
                "Page.getFrameTree",
                "Fetch.enable",
                "Page.enable",
                "Page.setInterceptFileChooserDialog",
                "Network.enable",
                "Network.setBypassServiceWorker",
            ]
        );
        assert_eq!(
            sink.events()[0],
            json!({"ev": "result", "id": 9, "result": {}})
        );
        // a pop-up in our context is closed; a frame navigation resets the world
        worker.sessions.lock().unwrap_or_else(|e| e.into_inner())["S"]
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .world = Some(4);
        chrome_out.write_all(b"{\"method\":\"Page.frameNavigated\",\"params\":{\"frame\":{\"id\":\"F1\"}},\"sessionId\":\"CS1\"}\0").await.unwrap();
        chrome_out.write_all(b"{\"method\":\"Target.targetCreated\",\"params\":{\"targetInfo\":{\"type\":\"page\",\"targetId\":\"P9\",\"browserContextId\":\"C1\"}}}\0").await.unwrap();
        let mut buf = Vec::new();
        chrome_in.read_until(0, &mut buf).await.unwrap();
        buf.pop();
        let msg: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(msg["method"], "Target.closeTarget");
        assert_eq!(msg["params"], json!({"targetId": "P9"}));
        assert_eq!(
            worker.sessions.lock().unwrap_or_else(|e| e.into_inner())["S"]
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .world,
            None
        );
        // Chromium goes away
        drop(chrome_out);
        for _ in 0..100 {
            if sink.events().iter().any(|e| e["ev"] == "browser_exited") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no browser_exited event");
    }
}
