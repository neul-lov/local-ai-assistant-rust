//! Core side of the browser worker: starts, talks to, measures and stops the worker process.
//!
//! The worker runs in its own process group (a new session) together with every Chromium process
//! it starts. Stopping means: ask politely (`shutdown` -> Chromium `Browser.close`), then close
//! stdin, then `killpg(SIGKILL)` the whole group. The group id is written to a pid file so a core
//! that crashed can sweep a leftover browser on its next start.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::base::JsonMap;
use lai_contracts::components::browser::BrowserWorkerHost;
use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::py::{os_error, py_int, py_str_opt, read_record, Record};
use crate::sys;

pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest event line read from the worker (16 MiB).
pub const MAX_EVENT: usize = 16 * 1024 * 1024;
const HEADLESS_SHELL: &str = "chrome-headless-shell-mac-arm64/chrome-headless-shell";
const HEADLESS_SHELL_X64: &str = "chrome-headless-shell-mac-x64/chrome-headless-shell";
/// Environment variables the worker keeps.
const WORKER_ENV: [&str; 5] = ["HOME", "LANG", "LC_ALL", "PATH", "TMPDIR"];

/// Live processes in a process group (empty if there are none). Injected by the composition root
/// (`lai_platform::process_memory::process_group_members`).
pub type GroupMembers = Arc<dyn Fn(i64) -> Vec<i64> + Send + Sync>;

/// How to start the worker: `program [args_prefix...] --event-fd N --executable PATH --profile-dir
/// DIR`. The core passes `std::env::current_exe()` and `["browser-worker"]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args_prefix: Vec<OsString>,
}

impl WorkerCommand {
    pub fn new(
        program: impl Into<PathBuf>,
        args_prefix: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args_prefix: args_prefix.into_iter().map(Into::into).collect(),
        }
    }

    /// `current_exe() browser-worker`.
    pub fn current_exe() -> std::io::Result<Self> {
        Ok(Self::new(std::env::current_exe()?, ["browser-worker"]))
    }
}

/// Folders with Chromium builds (`chromium-<build>`, `chromium_headless_shell-<build>`): the app's
/// own one, which cache cleaners leave alone, then Playwright's download cache.
const BUILD_ROOTS: [&str; 2] = [
    "Library/Application Support/LocalAIAssistant/chromium",
    "Library/Caches/ms-playwright",
];

/// The builds whose folder name starts with `prefix`, newest first within each root.
fn builds(home: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in BUILD_ROOTS {
        let mut here: Vec<PathBuf> = std::fs::read_dir(home.join(root))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(prefix))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // stable sort, like Python's sorted(..., reverse=True) on the key
        here.sort_by_key(|p| std::cmp::Reverse(build_number(p)));
        found.extend(here);
    }
    found
}

/// A Chromium to drive: the configured path, a downloaded headless shell, then Chrome/Chromium.app.
///
/// Nothing is downloaded. The configured path comes from the local config file, never over IPC.
pub fn find_chromium(configured: Option<&str>) -> Option<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    find_chromium_in(configured, &home)
}

/// [`find_chromium`] with an explicit home folder.
pub fn find_chromium_in(configured: Option<&str>, home: &Path) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(configured) = configured.filter(|c| !c.is_empty()) {
        candidates.push(expand_user(configured, home));
    }
    for shell in builds(home, "chromium_headless_shell-") {
        candidates.push(shell.join(HEADLESS_SHELL));
        candidates.push(shell.join(HEADLESS_SHELL_X64));
    }
    candidates.push(PathBuf::from(
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ));
    candidates.push(PathBuf::from(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ));
    candidates
        .into_iter()
        .find(|c| is_executable_file(c))
        .map(|c| c.display().to_string())
}

/// A Chromium that can show a window (for signing in): a cached full build, then
/// Chromium.app / Google Chrome.app. A headless shell cannot. Nothing is downloaded.
pub fn find_window_chromium() -> Option<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    find_window_chromium_in(&home, Path::new("/Applications"))
}

/// [`find_window_chromium`] with explicit home and applications folders.
pub fn find_window_chromium_in(home: &Path, applications: &Path) -> Option<String> {
    let mut candidates = Vec::new();
    for build in builds(home, "chromium-") {
        for arch in ["chrome-mac-arm64", "chrome-mac-x64", "chrome-mac"] {
            for app in ["Google Chrome for Testing", "Chromium"] {
                candidates.push(
                    build
                        .join(arch)
                        .join(format!("{app}.app/Contents/MacOS/{app}")),
                );
            }
        }
    }
    for app in ["Chromium", "Google Chrome"] {
        candidates.push(applications.join(format!("{app}.app/Contents/MacOS/{app}")));
    }
    candidates
        .into_iter()
        .find(|c| is_executable_file(c))
        .map(|c| c.display().to_string())
}

fn expand_user(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(path)
    }
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn build_number(path: &Path) -> i64 {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let tail = name.rsplit('-').next().unwrap_or("");
    if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
        tail.parse().unwrap_or(-1)
    } else {
        -1
    }
}

fn command_mentions(pid: i64, text: &str) -> bool {
    match std::process::Command::new("/bin/ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).contains(text),
        Err(_) => false,
    }
}

type Reply = oneshot::Sender<LaiResult<JsonMap>>;
type ExitCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct Process {
    pid: i64,
    exited: watch::Receiver<bool>,
}

impl Process {
    fn running(&self) -> bool {
        !*self.exited.borrow()
    }

    /// Waits up to `timeout` for the process to exit; `true` if it did.
    async fn wait(&self, timeout: Duration) -> bool {
        let mut rx = self.exited.clone();
        let exited = tokio::time::timeout(timeout, rx.wait_for(|e| *e))
            .await
            .is_ok();
        exited
    }
}

#[derive(Default)]
struct State {
    process: Option<Process>,
    profile_dir: Option<PathBuf>,
    hello: Option<Reply>,
    reader_task: Option<JoinHandle<()>>,
}

struct Inner {
    worker: WorkerCommand,
    executable: String,
    run_dir: PathBuf,
    log_path: PathBuf,
    pgid_file: PathBuf,
    group_members: GroupMembers,
    on_exit: Mutex<Vec<ExitCallback>>,
    state: Mutex<State>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Reply>>,
}

/// [`BrowserWorkerHost`] backed by a worker subprocess.
pub struct SubprocessBrowserHost {
    inner: Arc<Inner>,
}

impl SubprocessBrowserHost {
    pub fn new(
        worker: WorkerCommand,
        executable: impl Into<String>,
        run_dir: impl Into<PathBuf>,
        log_path: impl Into<PathBuf>,
        group_members: GroupMembers,
    ) -> Self {
        let run_dir = run_dir.into();
        Self {
            inner: Arc::new(Inner {
                worker,
                executable: executable.into(),
                pgid_file: run_dir.join("browser-worker.pgid"),
                run_dir,
                log_path: log_path.into(),
                group_members,
                on_exit: Mutex::new(Vec::new()),
                state: Mutex::new(State::default()),
                stdin: tokio::sync::Mutex::new(None),
                next: AtomicU64::new(0),
                pending: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The Chromium the worker drives.
    pub fn executable(&self) -> &str {
        &self.inner.executable
    }

    /// Called (once per worker) after the worker process has gone.
    pub fn on_exit(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.inner
            .on_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::new(callback));
    }

    /// Kills a browser left behind by a core that did not shut down cleanly.
    pub fn sweep_stale(&self) -> bool {
        self.inner.sweep_stale()
    }
}

impl Inner {
    fn process(&self) -> Option<Process> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process
            .clone()
    }

    fn alive(&self) -> bool {
        self.process().is_some_and(|p| p.running())
    }

    fn sweep_stale(&self) -> bool {
        let Ok(text) = std::fs::read_to_string(&self.pgid_file) else {
            return false;
        };
        let text = text.trim();
        let mut swept = false;
        let (pgid_text, profile) = text.split_once(' ').unwrap_or((text, ""));
        if let Ok(pgid) = pgid_text.trim().parse::<i64>() {
            let members = (self.group_members)(pgid);
            // Only a group that is really ours: the leader's command line names our profile folder
            // (the pid may have been reused by an unrelated program after a reboot).
            if !members.is_empty()
                && pgid != sys::own_process_group()
                && !profile.is_empty()
                && command_mentions(pgid, profile)
                && sys::kill_group(pgid)
            {
                swept = true;
            }
            if !profile.is_empty()
                && Path::new(profile).parent() == Some(self.run_dir.join("browser").as_path())
            {
                let _ = std::fs::remove_dir_all(profile);
            }
        }
        let _ = std::fs::remove_file(&self.pgid_file);
        swept
    }

    fn kill_group(&self, pgid: i64) {
        if !(self.group_members)(pgid).is_empty() {
            sys::kill_group(pgid);
        }
    }

    fn cleanup_files(&self) {
        let profile = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .profile_dir
            .clone();
        if let Some(profile) = profile {
            let _ = std::fs::remove_dir_all(profile);
        }
        let _ = std::fs::remove_file(&self.pgid_file);
    }

    fn fail_pending(&self, message: &str) {
        let pending: Vec<Reply> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for reply in pending {
            let _ = reply.send(Err(LaiError::browser(message)));
        }
    }

    fn take_hello(&self) -> Option<Reply> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hello
            .take()
    }

    async fn read_events(
        self: Arc<Self>,
        events: tokio::net::unix::pipe::Receiver,
        process: Process,
    ) {
        let mut reader = BufReader::with_capacity(64 * 1024, events);
        loop {
            let (line, last) = match read_record(&mut reader, b'\n', MAX_EVENT).await {
                Ok(Record::Data(line)) => (line, false),
                Ok(Record::Eof { partial }) if !partial.is_empty() => (partial, true),
                _ => break,
            };
            if let Ok(Value::Object(event)) = serde_json::from_slice::<Value>(&line) {
                self.dispatch(event);
            }
            if last {
                break;
            }
        }
        process.wait(Duration::from_secs(10)).await;
        self.fail_pending("the browser worker exited");
        if let Some(hello) = self.take_hello() {
            let _ = hello.send(Err(LaiError::browser(
                "the browser worker exited during startup",
            )));
        }
        self.kill_group(process.pid);
        self.cleanup_files();
        let callbacks = self
            .on_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for callback in callbacks {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
        }
    }

    fn dispatch(&self, event: JsonMap) {
        match event.get("ev").and_then(Value::as_str) {
            Some("hello") => {
                if let Some(hello) = self.take_hello() {
                    let _ = hello.send(Ok(event));
                }
            }
            Some("hello_failed") => {
                if let Some(hello) = self.take_hello() {
                    let _ = hello.send(Err(LaiError::browser(format!(
                        "the browser failed to start: {}",
                        py_str_opt(event.get("error"))
                    ))));
                }
            }
            Some("result") | Some("error") => {
                let id = event.get("id").and_then(py_int).unwrap_or(-1);
                let reply = u64::try_from(id).ok().and_then(|id| {
                    self.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                });
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(event));
                }
            }
            _ => {}
        }
    }

    async fn start(self: &Arc<Self>) -> LaiResult<JsonMap> {
        if self.alive() {
            return Err(LaiError::browser("the browser worker is already running"));
        }
        self.sweep_stale();
        let unavailable = |e: std::io::Error, path: &Path| {
            let (_, text) = os_error(&e, Some(&path.display().to_string()));
            LaiError::browser_unavailable(format!("could not start the browser worker: {text}"))
        };
        let base = self.run_dir.join("browser");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .map_err(|e| unavailable(e, &base))?;
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| unavailable(e, &base))?;
        let profile = base.join(uuid::Uuid::new_v4().simple().to_string());
        DirBuilder::new()
            .mode(0o700)
            .create(&profile)
            .map_err(|e| unavailable(e, &profile))?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .profile_dir = Some(profile.clone());
        let spawned = self.spawn_worker(&profile);
        let (mut child, events) = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(err);
            }
        };
        let stdin = child.stdin.take();
        let pid = i64::from(child.id().unwrap_or(0));
        let (exit_tx, exit_rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = child.wait().await;
            let _ = exit_tx.send(true);
        });
        let process = Process {
            pid,
            exited: exit_rx,
        };
        *self.stdin.lock().await = stdin;
        if let Ok(mut file) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.pgid_file)
        {
            let _ = write!(file, "{pid} {}", profile.display());
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        let (hello_tx, hello_rx) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.process = Some(process.clone());
            state.hello = Some(hello_tx);
        }
        let reader = tokio::spawn(self.clone().read_events(events, process));
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reader_task = Some(reader);
        let failure = match tokio::time::timeout(STARTUP_TIMEOUT, hello_rx).await {
            Ok(Ok(Ok(hello))) => return Ok(hello),
            Ok(Ok(Err(err))) => err.into_message(),
            Ok(Err(_)) => "the browser worker exited during startup".to_string(),
            Err(_) => "the browser did not start in time".to_string(),
        };
        self.shutdown(Duration::from_secs(2)).await;
        Err(LaiError::browser_unavailable(failure))
    }

    #[allow(clippy::result_large_err)]
    fn spawn_worker(
        &self,
        profile: &Path,
    ) -> LaiResult<(tokio::process::Child, tokio::net::unix::pipe::Receiver)> {
        let program = self.worker.program.display().to_string();
        let fail = |e: std::io::Error, path: Option<&str>| {
            let (_, text) = os_error(&e, path);
            LaiError::browser_unavailable(format!("could not start the browser worker: {text}"))
        };
        let (events_tx, events_rx) = tokio::net::unix::pipe::pipe().map_err(|e| fail(e, None))?;
        let write_fd = events_tx.into_blocking_fd().map_err(|e| fail(e, None))?;
        if let Some(parent) = self.log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log_path = self.log_path.display().to_string();
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.log_path)
            .map_err(|e| fail(e, Some(&log_path)))?;
        // An existing log file is tightened too (`.mode` only applies on creation, L-3).
        log.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| fail(e, Some(&log_path)))?;
        let log2 = log.try_clone().map_err(|e| fail(e, Some(&log_path)))?;
        let mut cmd = tokio::process::Command::new(&self.worker.program);
        cmd.args(&self.worker.args_prefix)
            .arg("--event-fd")
            .arg(write_fd.as_raw_fd().to_string())
            .arg("--executable")
            .arg(&self.executable)
            .arg("--profile-dir")
            .arg(profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2))
            .env_clear()
            .envs(std::env::vars_os().filter(|(k, _)| WORKER_ENV.iter().any(|w| k == w)))
            .kill_on_drop(false);
        sys::spawn_in_new_session_with_fd(&mut cmd, write_fd.as_raw_fd());
        let child = cmd.spawn().map_err(|e| fail(e, Some(&program)))?;
        drop(write_fd); // the worker holds the only write end now
        Ok((child, events_rx))
    }

    async fn call(&self, op: &str, timeout: f64, args: JsonMap) -> LaiResult<JsonMap> {
        let not_running = || LaiError::browser("the browser is not running");
        if !self.alive() {
            return Err(not_running());
        }
        let cmd_id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let mut message = JsonMap::new();
        message.insert("id".into(), Value::from(cmd_id));
        message.insert("op".into(), Value::from(op));
        for (k, v) in args {
            if k != "id" && k != "op" {
                message.insert(k, v);
            }
        }
        let mut line =
            serde_json::to_vec(&message).map_err(|e| LaiError::internal(e.to_string()))?;
        line.push(b'\n');
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cmd_id, tx);
        let written = {
            let mut stdin = self.stdin.lock().await;
            match stdin.as_mut() {
                None => Err(()),
                Some(stdin) => match stdin.write_all(&line).await {
                    Ok(()) => stdin.flush().await.map_err(|_| ()),
                    Err(_) => Err(()),
                },
            }
        };
        let reply = match written {
            Err(()) => Err(not_running()),
            Ok(()) => {
                let limit = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::ZERO);
                match tokio::time::timeout(limit, rx).await {
                    Err(_) => Err(LaiError::browser(format!(
                        "the browser did not answer in time ({op})"
                    ))),
                    Ok(Err(_)) => Err(LaiError::browser("the browser worker exited")),
                    Ok(Ok(reply)) => reply,
                }
            }
        };
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cmd_id);
        let reply = reply?;
        if reply.get("ev").and_then(Value::as_str) == Some("error") {
            let details = match reply.get("details") {
                Some(Value::Object(d)) => d.clone(),
                _ => JsonMap::new(),
            };
            return Err(LaiError::browser_op(
                py_str_opt(reply.get("code")),
                py_str_opt(reply.get("message")),
                details,
            ));
        }
        Ok(match reply.get("result") {
            Some(Value::Object(result)) => result.clone(),
            _ => JsonMap::new(),
        })
    }

    async fn shutdown(&self, timeout: Duration) {
        let Some(process) = self.process() else {
            self.cleanup_files();
            return;
        };
        let stdin = self.stdin.lock().await.take();
        if process.running() {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(b"{\"op\":\"shutdown\"}\n").await;
                let _ = stdin.flush().await;
                drop(stdin);
            }
            if !process.wait(timeout).await {
                log::warn!(
                    "browser worker did not stop in {:.0}s; killing it",
                    timeout.as_secs_f64()
                );
            }
        }
        self.kill_group(process.pid);
        process.wait(Duration::from_secs(5)).await;
        let reader = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reader_task
            .take();
        if let Some(mut reader) = reader {
            if tokio::time::timeout(Duration::from_secs(5), &mut reader)
                .await
                .is_err()
            {
                // still running: leave it to finish on its own
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reader_task = Some(reader);
            }
        }
        self.fail_pending("the browser was stopped");
        self.cleanup_files();
    }
}

#[async_trait]
impl BrowserWorkerHost for SubprocessBrowserHost {
    fn pid(&self) -> Option<i64> {
        self.inner.process().filter(Process::running).map(|p| p.pid)
    }

    fn alive(&self) -> bool {
        self.inner.alive()
    }

    async fn start(&self) -> LaiResult<JsonMap> {
        self.inner.start().await
    }

    async fn call(&self, op: &str, timeout: f64, args: JsonMap) -> LaiResult<JsonMap> {
        self.inner.call(op, timeout, args).await
    }

    fn process_ids(&self) -> Vec<i64> {
        match self.pid() {
            Some(pid) => (self.inner.group_members)(pid),
            None => Vec::new(),
        }
    }

    async fn shutdown(&self, timeout: f64) {
        let timeout = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::ZERO);
        self.inner.shutdown(timeout).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_window_needs_a_full_chromium() {
        let home = tempfile::tempdir().unwrap();
        let apps = home.path().join("Applications");
        let cache = home.path().join("Library/Caches/ms-playwright");
        exe(&cache
            .join("chromium_headless_shell-1200")
            .join(HEADLESS_SHELL));
        assert_eq!(find_window_chromium_in(home.path(), &apps), None);
        exe(&apps.join("Google Chrome.app/Contents/MacOS/Google Chrome"));
        assert!(find_window_chromium_in(home.path(), &apps)
            .unwrap()
            .ends_with("Google Chrome"));
        exe(&cache.join(
            "chromium-1243/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        ));
        assert!(find_window_chromium_in(home.path(), &apps)
            .unwrap()
            .contains("chromium-1243"));
        exe(&home
            .path()
            .join("Library/Application Support/LocalAIAssistant/chromium/chromium-1200")
            .join("chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"));
        assert!(find_window_chromium_in(home.path(), &apps)
            .unwrap()
            .contains("LocalAIAssistant/chromium/chromium-1200"));
    }

    #[test]
    fn find_chromium_prefers_config_then_newest_headless_shell() {
        let home = tempfile::tempdir().unwrap();
        let cache = home.path().join("Library/Caches/ms-playwright");
        assert_eq!(find_chromium_in(Some("~/nope"), home.path()), None);
        exe(&cache
            .join("chromium_headless_shell-1100")
            .join(HEADLESS_SHELL));
        exe(&cache
            .join("chromium_headless_shell-1200")
            .join(HEADLESS_SHELL_X64));
        exe(&cache
            .join("chromium_headless_shell-old")
            .join(HEADLESS_SHELL));
        let found = find_chromium_in(None, home.path()).unwrap();
        assert!(
            found.ends_with(
                "chromium_headless_shell-1200/chrome-headless-shell-mac-x64/chrome-headless-shell"
            ),
            "{found}"
        );
        exe(&home.path().join("my/chrome"));
        assert_eq!(
            find_chromium_in(Some("~/my/chrome"), home.path()).unwrap(),
            home.path().join("my/chrome").display().to_string()
        );
        // not executable: skipped
        let plain = home.path().join("plain");
        std::fs::write(&plain, b"x").unwrap();
        assert!(find_chromium_in(Some(plain.to_str().unwrap()), home.path())
            .unwrap()
            .contains("1200"));
        assert_eq!(
            build_number(Path::new("chromium_headless_shell-1200")),
            1200
        );
        assert_eq!(build_number(Path::new("chromium_headless_shell-x")), -1);
    }

    #[tokio::test]
    async fn calls_fail_cleanly_when_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let host = SubprocessBrowserHost::new(
            WorkerCommand::new("/nonexistent/worker", ["browser-worker"]),
            "/nonexistent/chrome",
            dir.path().join("run"),
            dir.path().join("log/browser.log"),
            Arc::new(|_| Vec::new()),
        );
        assert!(!host.alive() && host.pid().is_none() && host.process_ids().is_empty());
        let err = host.call("open", 1.0, JsonMap::new()).await.unwrap_err();
        assert_eq!(err.message, "the browser is not running");
        host.shutdown(1.0).await;
        let err = host.start().await.unwrap_err();
        assert_eq!(
            err.kind,
            lai_contracts::errors::ErrorKind::BrowserUnavailable
        );
        assert_eq!(
            err.message,
            "could not start the browser worker: [Errno 2] No such file or directory: '/nonexistent/worker'"
        );
        // the profile folder was removed again, the base stays private
        let base = dir.path().join("run/browser");
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
        assert_eq!(
            std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn sweep_ignores_garbage_and_foreign_groups() {
        let dir = tempfile::tempdir().unwrap();
        let host = SubprocessBrowserHost::new(
            WorkerCommand::new("/x", Vec::<OsString>::new()),
            "/c",
            dir.path(),
            dir.path().join("l"),
            Arc::new(|pgid| vec![pgid]),
        );
        assert!(!host.sweep_stale()); // no file
        std::fs::write(dir.path().join("browser-worker.pgid"), "garbage").unwrap();
        assert!(!host.sweep_stale());
        assert!(!dir.path().join("browser-worker.pgid").exists());
        // our own group is never killed; a profile outside run_dir/browser is never removed
        let outside = dir.path().join("elsewhere");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(
            dir.path().join("browser-worker.pgid"),
            format!("{} {}", sys::own_process_group(), outside.display()),
        )
        .unwrap();
        assert!(!host.sweep_stale());
        assert!(outside.exists());
    }
}
