//! Core side of the native screen helper (`LAINativeHelper`, Phase 5).
//!
//! The helper is a small Swift executable (ScreenCaptureKit, Vision OCR, Accessibility). It runs
//! in its own process group and speaks JSON lines over stdin/stdout:
//!
//! ```text
//! -> {"id": 1, "op": "capture", "args": {...}}
//! <- {"id": 1, "ok": true, "result": {...}}
//! <- {"id": 2, "ok": false, "error": {"code": "permission_denied", "message": "..."}}
//! ```
//!
//! Operations: `hello`, `permissions`, `request_permission`, `frontmost`, `capture`, `shutdown`,
//! (Phase 6, see [`keychain`]) `keychain_set`, `keychain_get`, `keychain_delete`, and (Phase 8,
//! see [`pressure`]) `system.pressure`.
//! Images never cross this pipe: only text, hashes and sizes do.
//!
//! Stopping: `shutdown`, then close stdin, then `killpg(SIGKILL)` after a grace period. Dropping
//! the last handle kills the group too, so a helper never outlives its host.

pub mod automation;
pub mod keychain;
pub mod pressure;

pub use automation::NativeAutomation;
pub use keychain::{HelperResolver, NativeKeychain};
pub use pressure::NativePressure;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::screen::{
    FrontmostApp, HelperCapture, HelperCaptureRequest, NativePermission, NativePermissions,
    ScreenHelper, ScreenHelperLauncher,
};
use lai_contracts::errors::{LaiError, LaiResult};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, watch};

/// Name of the helper executable.
pub const HELPER_NAME: &str = "LAINativeHelper";
/// Environment variable naming the helper executable.
pub const HELPER_ENV: &str = "LAI_NATIVE_HELPER";
/// Protocol version the helper must report in `hello`.
pub const HELPER_PROTOCOL: i64 = 1;
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Capture includes OCR of a full display.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);
pub const STOP_GRACE: Duration = Duration::from_secs(2);
/// Longest line read from the helper (4 MiB; OCR text is capped far below that).
pub const MAX_LINE: usize = 4 * 1024 * 1024;
/// Environment variables the helper keeps.
const HELPER_ENV_KEEP: [&str; 5] = ["HOME", "LANG", "LC_ALL", "PATH", "TMPDIR"];
const LOG_TARGET: &str = "lai_core.infrastructure.screen";

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Where to look for the helper, in order: `$LAI_NATIVE_HELPER`, next to the core executable,
/// then the SwiftPM build folders of a checkout (`apps/macos/.build/{release,debug}`, also the
/// per-architecture folders). Nothing is downloaded or built.
pub fn helper_candidates(
    env_value: Option<&str>,
    exe: Option<&Path>,
    repo_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(value) = env_value.filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(value));
    }
    if let Some(dir) = exe.and_then(Path::parent) {
        out.push(dir.join(HELPER_NAME));
    }
    if let Some(root) = repo_root {
        let build = root.join("apps").join("macos").join(".build");
        for config in ["release", "debug"] {
            out.push(build.join(config).join(HELPER_NAME));
            for arch in ["arm64-apple-macosx", "x86_64-apple-macosx"] {
                out.push(build.join(arch).join(config).join(HELPER_NAME));
            }
        }
    }
    out
}

/// The first existing executable of [`helper_candidates`].
pub fn find_helper(
    env_value: Option<&str>,
    exe: Option<&Path>,
    repo_root: Option<&Path>,
) -> Option<PathBuf> {
    helper_candidates(env_value, exe, repo_root)
        .into_iter()
        .find(|p| is_executable_file(p))
}

/// How to start the helper: `program [args...]` (tests use an interpreter and a script).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl HelperCommand {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }
}

/// Starts [`SubprocessScreenHelper`]s.
pub struct SubprocessHelperLauncher {
    resolver: HelperResolver,
    log_path: Option<PathBuf>,
}

impl SubprocessHelperLauncher {
    /// `command`: `None` when no helper was found (every launch then fails with NOT_FOUND).
    pub fn new(command: Option<HelperCommand>, log_path: Option<PathBuf>) -> Self {
        Self {
            resolver: Arc::new(move || command.clone()),
            log_path,
        }
    }

    /// Look the helper up again on every check and launch, so a helper built while the core is
    /// running is found without restarting the core (P5-L8).
    pub fn with_resolver(resolver: HelperResolver, log_path: Option<PathBuf>) -> Self {
        Self { resolver, log_path }
    }
}

#[async_trait]
impl ScreenHelperLauncher for SubprocessHelperLauncher {
    fn executable(&self) -> Option<String> {
        (self.resolver)()
            .map(|c| c.program.display().to_string())
    }

    async fn launch(&self) -> LaiResult<Arc<dyn ScreenHelper>> {
        let Some(command) = (self.resolver)() else {
            return Err(LaiError::not_found(
                "the screen helper (LAINativeHelper) was not found",
            ));
        };
        let helper = SubprocessScreenHelper::start(&command, self.log_path.as_deref()).await?;
        Ok(Arc::new(helper))
    }
}

type Reply = oneshot::Sender<LaiResult<Value>>;

struct Shared {
    pending: Mutex<HashMap<u64, Reply>>,
    exited: AtomicBool,
}

impl Shared {
    fn fail_all(&self, message: &str) {
        let pending: Vec<Reply> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, r)| r)
            .collect();
        for reply in pending {
            let _ = reply.send(Err(LaiError::internal(message.to_string())));
        }
    }
}

/// One running helper process.
pub struct SubprocessScreenHelper {
    pid: i64,
    shared: Arc<Shared>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    exited_rx: watch::Receiver<bool>,
    next: AtomicU64,
    stopped: AtomicBool,
}

/// Open (or create) the helper's stderr log with mode 0600, refusing a symlink and tightening the
/// mode of an existing file too (P5-L6 / L-3).
fn open_private_log(path: &Path) -> std::io::Result<std::fs::File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Highest descriptor number (exclusive) the helper may have inherited: the soft
/// `RLIMIT_NOFILE`, capped so the scan between fork and exec stays short. Read before fork.
fn inherited_fd_limit() -> std::os::fd::RawFd {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct we pass.
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    if !ok || limit.rlim_cur == libc::RLIM_INFINITY {
        return 65_536;
    }
    limit.rlim_cur.clamp(256, 65_536) as std::os::fd::RawFd
}

fn kill_group(pid: i64, signal: libc::c_int) {
    if pid > 0 {
        // The helper leads its own process group (pgid == pid).
        // SAFETY: plain syscall on a pid we started; errors (ESRCH) are ignored.
        unsafe {
            libc::killpg(pid as libc::pid_t, signal);
        }
    }
}

fn helper_error(error: &Value) -> LaiError {
    let code = error.get("code").and_then(Value::as_str).unwrap_or("error");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the screen helper failed")
        .chars()
        .take(1000)
        .collect::<String>();
    let err = match code {
        "permission_denied" | "accessibility_required" => LaiError::permission_denied(message),
        "not_found" => LaiError::not_found(message),
        "unavailable" => LaiError::automation_unavailable(message),
        "invalid" | "refused" | "stale" | "unsupported" => LaiError::validation(message),
        "timeout" => LaiError::timeout(message),
        _ => LaiError::internal(message),
    };
    err.detail("helper_code", code)
}

impl SubprocessScreenHelper {
    /// Start the helper and wait for its `hello`.
    pub async fn start(command: &HelperCommand, log_path: Option<&Path>) -> LaiResult<Self> {
        let mut cmd = tokio::process::Command::new(&command.program);
        cmd.args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env_clear()
            .process_group(0)
            .kill_on_drop(true);
        for key in HELPER_ENV_KEEP {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        // Test hooks for fake helpers (never set in production).
        for (key, value) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("LAI_FAKE_HELPER_") {
                cmd.env(key, value);
            }
        }
        let stderr = match log_path {
            Some(path) => open_private_log(path)
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
            None => Stdio::null(),
        };
        cmd.stderr(stderr);
        let fd_limit = inherited_fd_limit();
        // SAFETY: between fork and exec only `fcntl`, which is async-signal-safe: every inherited
        // descriptor above stdio becomes close-on-exec (Python's `close_fds=True`; Rust's
        // `Command` keeps descriptors an ancestor left open without close-on-exec).
        unsafe {
            cmd.pre_exec(move || {
                for fd in 3..fd_limit {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
        let mut child: Child = cmd.spawn().map_err(|e| {
            LaiError::internal("could not start the screen helper")
                .detail("program", command.program.display().to_string())
                .detail("error", e.to_string())
        })?;
        let pid = child.id().map(i64::from).unwrap_or(-1);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            exited: AtomicBool::new(false),
        });
        let (exited_tx, exited_rx) = watch::channel(false);

        // Reader: dispatch replies by id; on EOF fail whatever is pending.
        let reader_shared = shared.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match (&mut reader)
                    .take(MAX_LINE as u64 + 1)
                    .read_until(b'\n', &mut line)
                    .await
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.len() > MAX_LINE => {
                        log::warn!(target: LOG_TARGET, "screen helper line too long; stopping");
                        break;
                    }
                    Ok(_) => {}
                }
                let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                    log::warn!(target: LOG_TARGET, "screen helper wrote a line that is not JSON");
                    continue;
                };
                let Some(id) = message.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let reply = reader_shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                if let Some(reply) = reply {
                    let result = if message.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(message.get("result").cloned().unwrap_or(Value::Null))
                    } else {
                        Err(helper_error(message.get("error").unwrap_or(&Value::Null)))
                    };
                    let _ = reply.send(result);
                }
            }
            reader_shared.exited.store(true, Ordering::SeqCst);
            reader_shared.fail_all("the screen helper exited");
        });

        // Reaper: owns the child; reports its exit.
        let reaper_shared = shared.clone();
        tokio::spawn(async move {
            let _ = child.wait().await;
            reaper_shared.exited.store(true, Ordering::SeqCst);
            reaper_shared.fail_all("the screen helper exited");
            let _ = exited_tx.send(true);
        });

        let helper = Self {
            pid,
            shared,
            stdin: tokio::sync::Mutex::new(stdin),
            exited_rx,
            next: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
        };
        let hello: Value = match helper.call("hello", json!({}), STARTUP_TIMEOUT).await {
            Ok(v) => v,
            Err(err) => {
                helper.stop().await;
                return Err(err);
            }
        };
        let protocol = hello.get("protocol").and_then(Value::as_i64);
        if protocol != Some(HELPER_PROTOCOL) {
            helper.stop().await;
            return Err(
                LaiError::internal("the screen helper speaks another protocol version")
                    .detail("protocol", protocol),
            );
        }
        Ok(helper)
    }

    pub async fn call(&self, op: &str, args: Value, timeout: Duration) -> LaiResult<Value> {
        if self.shared.exited.load(Ordering::SeqCst) {
            return Err(LaiError::internal("the screen helper is not running"));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let mut line =
            serde_json::to_vec(&json!({"id": id, "op": op, "args": args})).map_err(|e| {
                LaiError::internal("could not encode a helper request")
                    .detail("error", e.to_string())
            })?;
        line.push(b'\n');
        {
            let mut stdin = self.stdin.lock().await;
            let written = match stdin.as_mut() {
                Some(pipe) => pipe.write_all(&line).await.and(pipe.flush().await),
                None => Err(std::io::Error::other("stdin closed")),
            };
            if written.is_err() {
                self.shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return Err(LaiError::internal("the screen helper is not running"));
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LaiError::internal("the screen helper exited")),
            Err(_) => {
                self.shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(LaiError::timeout("the screen helper did not answer in time").detail("op", op))
            }
        }
    }

    /// Send one raw operation (tests check the helper's own refusals with it).
    #[doc(hidden)]
    pub async fn raw_request(&self, op: &str, args: Value) -> LaiResult<Value> {
        self.call(op, args, REQUEST_TIMEOUT).await
    }

    async fn call_as<T: DeserializeOwned>(
        &self,
        op: &str,
        args: Value,
        timeout: Duration,
    ) -> LaiResult<T> {
        let value = self.call(op, args, timeout).await?;
        serde_json::from_value(value).map_err(|e| {
            LaiError::internal("the screen helper sent an invalid answer")
                .detail("op", op)
                .detail("error", e.to_string())
        })
    }
}

#[async_trait]
impl ScreenHelper for SubprocessScreenHelper {
    fn pid(&self) -> Option<i64> {
        (self.pid > 0).then_some(self.pid)
    }

    fn is_running(&self) -> bool {
        !self.shared.exited.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst)
    }

    async fn permissions(&self) -> LaiResult<NativePermissions> {
        self.call_as("permissions", json!({}), REQUEST_TIMEOUT)
            .await
    }

    async fn request_permission(&self, permission: NativePermission) -> LaiResult<bool> {
        let value = self
            .call(
                "request_permission",
                json!({"permission": permission.as_str()}),
                REQUEST_TIMEOUT,
            )
            .await?;
        Ok(value
            .get("granted")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    async fn frontmost(&self) -> LaiResult<FrontmostApp> {
        self.call_as("frontmost", json!({}), REQUEST_TIMEOUT).await
    }

    async fn capture(&self, request: HelperCaptureRequest) -> LaiResult<HelperCapture> {
        let args = serde_json::to_value(&request).map_err(|e| {
            LaiError::internal("could not encode a capture request").detail("error", e.to_string())
        })?;
        self.call_as("capture", args, CAPTURE_TIMEOUT).await
    }

    async fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.shared.exited.load(Ordering::SeqCst) {
            let _ = self.call("shutdown", json!({}), STOP_GRACE).await;
        }
        // Closing stdin also ends a helper that ignored `shutdown`.
        self.stdin.lock().await.take();
        let mut rx = self.exited_rx.clone();
        let exited = tokio::time::timeout(STOP_GRACE, rx.wait_for(|e| *e))
            .await
            .is_ok();
        // Kill the whole group either way: nothing the helper started may outlive it.
        kill_group(self.pid, libc::SIGKILL);
        if !exited {
            let _ = tokio::time::timeout(STOP_GRACE, rx.wait_for(|e| *e)).await;
        }
        self.shared.fail_all("the screen helper was stopped");
    }
}

impl Drop for SubprocessScreenHelper {
    fn drop(&mut self) {
        kill_group(self.pid, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_in_order() {
        let c = helper_candidates(
            Some("/opt/helper"),
            Some(Path::new("/repo/core/target/release/lai-core")),
            Some(Path::new("/repo")),
        );
        assert_eq!(c[0], PathBuf::from("/opt/helper"));
        assert_eq!(
            c[1],
            PathBuf::from("/repo/core/target/release/LAINativeHelper")
        );
        assert_eq!(
            c[2],
            PathBuf::from("/repo/apps/macos/.build/release/LAINativeHelper")
        );
        assert!(c.contains(&PathBuf::from(
            "/repo/apps/macos/.build/arm64-apple-macosx/debug/LAINativeHelper"
        )));
        assert!(helper_candidates(Some(""), None, None).is_empty());
    }

    #[test]
    fn find_helper_needs_an_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HELPER_NAME);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        let env = path.display().to_string();
        assert_eq!(find_helper(Some(&env), None, None), None);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_helper(Some(&env), None, None), Some(path));
    }

    #[test]
    fn helper_errors_map_to_codes() {
        use lai_contracts::errors::ErrorCode;
        let err = helper_error(&json!({"code": "permission_denied", "message": "no"}));
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        let err = helper_error(&json!({"code": "boom"}));
        assert_eq!(err.code, ErrorCode::InternalError);
    }
}
