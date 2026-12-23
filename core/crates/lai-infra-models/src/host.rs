//! `EngineHost` backed by a dedicated worker process (`python -m lai_engines.worker`, see
//! `core/engines`).
//!
//! Isolation is the point: a native crash, a Metal abort or an out-of-memory kill takes down only the
//! worker; the core notices EOF on the event pipe, fails every in-flight call with `MODEL_CRASHED`
//! and reports the exit through the exit handler.
//!
//! Protocol: commands are JSON lines on the worker's stdin; events are JSON lines on an inherited
//! pipe whose fd number is passed as `--event-fd N`; the worker's stdout and stderr both go to the
//! private engine log.

use std::collections::HashMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::governor::MAX_TOKEN_PAUSE_MS;
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, EngineExit, EngineHost, EngineHostFactory, EngineInfo,
    EngineLoadSpec, ExitHandler, FinishReason, GenerationChunk, GenerationRequest,
};
use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

/// The worker module started with `<python> -m`.
pub const WORKER_MODULE: &str = "lai_engines.worker";

const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const COUNT_TIMEOUT: Duration = Duration::from_secs(60);
const EMBED_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_EVENT_LINE: usize = 4 * 1024 * 1024;
/// After EOF on the event pipe: how long to wait for the process before killing it, then after.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const KILL_WAIT: Duration = Duration::from_secs(10);
const REAP_POLL: Duration = Duration::from_millis(20);

/// Measured physical footprint of a pid (Python `lai_core.platform.process_memory`), injected.
pub type FootprintFn = Arc<dyn Fn(i64) -> Option<i64> + Send + Sync>;

type Event = Map<String, Value>;
type Handler = Arc<dyn Fn(EngineExit) + Send + Sync>;

#[derive(Clone)]
pub struct EngineHostConfig {
    /// Engine log (worker stdout + stderr), created `0600` in a `0700` directory.
    pub log_path: PathBuf,
    /// Seconds to wait for the `loaded` event.
    pub load_timeout: f64,
    pub footprint: FootprintFn,
    /// Interpreter that can import `lai_engines` (default `python3`).
    pub python: PathBuf,
    /// Full environment for the worker; `None` inherits the core's environment. Either way
    /// `TOKENIZERS_PARALLELISM` defaults to `false` and `HF_HUB_OFFLINE` / `TRANSFORMERS_OFFLINE`
    /// are forced to `1`.
    pub env: Option<HashMap<String, String>>,
}

impl EngineHostConfig {
    pub fn new(log_path: PathBuf, load_timeout: f64, footprint: FootprintFn) -> Self {
        Self {
            log_path,
            load_timeout,
            footprint,
            python: PathBuf::from("python3"),
            env: None,
        }
    }
}

enum StreamItem {
    Event(Event),
    Crash,
}

struct State {
    started: bool,
    pid: Option<i64>,
    child: Option<Child>,
    waiters: HashMap<String, oneshot::Sender<LaiResult<Event>>>,
    streams: HashMap<String, mpsc::UnboundedSender<StreamItem>>,
    expected_exit: bool,
    exit_detail: String,
}

struct Inner {
    config: EngineHostConfig,
    state: Mutex<State>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    exited: watch::Sender<bool>,
    exit_handler: Mutex<Option<Handler>>,
    /// Abandoned generations still being cancelled and drained.
    drains: watch::Sender<usize>,
}

fn not_running() -> LaiError {
    LaiError::model_crashed("the engine process is not running")
}

fn invalid_event() -> LaiError {
    LaiError::model("the engine sent an invalid event")
}

/// Python `str(value)` for event fields.
fn py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(other) => other.to_string(),
    }
}

/// Python `int(value)`.
fn py_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python `float(value)`.
fn py_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn duration_secs(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX)
}

fn open_private_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    // `.mode(0o600)` only applies when creating; tighten an existing file as well, and never
    // follow a symlink (L-3).
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// A pipe whose both ends are close-on-exec, so no other child spawned concurrently inherits them.
fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: fd plumbing for spawning the worker. `fds` is a valid two-element buffer; on success
    // both descriptors are fresh and owned by nobody else, so wrapping them in `OwnedFd` is sound.
    unsafe {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let rc = libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let rc = {
            let rc = libc::pipe(fds.as_mut_ptr());
            if rc == 0 {
                libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
            rc
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

fn exit_code(status: std::process::ExitStatus) -> Option<i64> {
    status
        .code()
        .map(i64::from)
        .or_else(|| status.signal().map(|s| -i64::from(s)))
}

/// `readline()` with a length limit (Python's `StreamReader(limit=...)`).
async fn read_line_limited<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<usize> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(buf.len());
        }
        if let Some(i) = available.iter().position(|b| *b == b'\n') {
            buf.extend_from_slice(&available[..=i]);
            reader.consume(i + 1);
            if buf.len() > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "event line too long",
                ));
            }
            return Ok(buf.len());
        }
        let n = available.len();
        buf.extend_from_slice(available);
        reader.consume(n);
        if buf.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "event line too long",
            ));
        }
    }
}

enum WaitError {
    Timeout,
    Failed(Box<LaiError>),
}

impl From<LaiError> for WaitError {
    fn from(err: LaiError) -> Self {
        WaitError::Failed(Box::new(err))
    }
}

async fn wait_event(
    rx: oneshot::Receiver<LaiResult<Event>>,
    timeout: Duration,
) -> Result<Event, WaitError> {
    match tokio::time::timeout(timeout, rx).await {
        Err(_) => Err(WaitError::Timeout),
        Ok(Err(_)) => Err(WaitError::Failed(Box::new(not_running()))),
        Ok(Ok(result)) => result.map_err(WaitError::from),
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_exited(&self) -> bool {
        *self.exited.borrow()
    }

    fn alive(&self) -> bool {
        self.state().started && !self.is_exited()
    }

    fn register_waiter(&self, key: String) -> oneshot::Receiver<LaiResult<Event>> {
        let (tx, rx) = oneshot::channel();
        self.state().waiters.insert(key, tx);
        rx
    }

    fn remove_stream(&self, gen_id: &str) {
        self.state().streams.remove(gen_id);
    }

    // ------------------------------------------------------------------ process plumbing

    fn spawn(self: &Arc<Self>) -> LaiResult<oneshot::Receiver<LaiResult<Event>>> {
        {
            let mut state = self.state();
            if state.started {
                return Err(LaiError::conflict("this engine host has already been used"));
            }
            state.started = true;
        }
        match self.spawn_process() {
            Ok(rx) => Ok(rx),
            Err(err) => {
                self.state().started = false;
                Err(
                    LaiError::model_load("the engine process could not be started")
                        .detail("error", err.to_string()),
                )
            }
        }
    }

    fn spawn_process(self: &Arc<Self>) -> io::Result<oneshot::Receiver<LaiResult<Event>>> {
        let (read_fd, write_fd) = cloexec_pipe()?;
        let log = open_private_append(&self.config.log_path)?;
        let log_err = log.try_clone()?;
        let raw_write = write_fd.as_raw_fd();

        let mut cmd = Command::new(&self.config.python);
        cmd.arg("-m")
            .arg(WORKER_MODULE)
            .arg("--event-fd")
            .arg(raw_write.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        if let Some(env) = &self.config.env {
            cmd.env_clear().envs(env);
            if !env.contains_key("TOKENIZERS_PARALLELISM") {
                cmd.env("TOKENIZERS_PARALLELISM", "false");
            }
        } else if std::env::var_os("TOKENIZERS_PARALLELISM").is_none() {
            cmd.env("TOKENIZERS_PARALLELISM", "false");
        }
        cmd.env("HF_HUB_OFFLINE", "1"); // never download anything implicitly
        cmd.env("TRANSFORMERS_OFFLINE", "1");
        let fd_limit = inherited_fd_limit();
        // SAFETY: fd plumbing between fork and exec. Only async-signal-safe calls: mark every
        // other inherited descriptor close-on-exec (Python's `close_fds=True`; Rust's `Command`
        // keeps descriptors an ancestor left open), clear close-on-exec on the event pipe's write
        // end (Python's `pass_fds`) and start a new session (`start_new_session=True`).
        unsafe {
            cmd.pre_exec(move || {
                for fd in 3..fd_limit {
                    if fd == raw_write {
                        continue;
                    }
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                if libc::fcntl(raw_write, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        drop(write_fd);
        let stdin = child.stdin.take();
        let pid = child.id().map(i64::from);
        let receiver = tokio::net::unix::pipe::Receiver::from_owned_fd(read_fd)?;

        let hello = {
            let mut state = self.state();
            state.child = Some(child);
            state.pid = pid;
            let (tx, rx) = oneshot::channel();
            state.waiters.insert("hello".into(), tx);
            rx
        };
        // Nobody else can hold the stdin lock before the process exists.
        if let Ok(mut slot) = self.stdin.try_lock() {
            *slot = stdin;
        }
        let inner = Arc::clone(self);
        tokio::spawn(async move { inner.read_events(receiver).await });
        Ok(hello)
    }

    async fn send(&self, command: Value) -> LaiResult<()> {
        if !self.alive() {
            return Err(not_running());
        }
        let mut line = command.to_string();
        line.push('\n');
        let mut slot = self.stdin.lock().await;
        let Some(stdin) = slot.as_mut() else {
            return Err(not_running());
        };
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        written.map_err(|_| not_running())
    }

    fn resolve(&self, key: &str, event: Event) {
        let waiter = self.state().waiters.remove(key);
        if let Some(tx) = waiter {
            let _ = tx.send(Ok(event));
        }
    }

    fn dispatch(&self, line: &[u8]) {
        let event = match serde_json::from_slice::<Value>(line) {
            Ok(Value::Object(map)) if map.contains_key("ev") => map,
            _ => {
                let shown: Vec<u8> = line.iter().take(200).copied().collect();
                log::warn!("engine.bad_event line={}", String::from_utf8_lossy(&shown));
                return;
            }
        };
        let kind = event.get("ev").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "chunk" | "done" | "gen_failed" => {
                let id = py_str(event.get("id"));
                let sender = self.state().streams.get(&id).cloned();
                if let Some(tx) = sender {
                    let _ = tx.send(StreamItem::Event(event));
                }
            }
            "embedded" | "embed_failed" => {
                let key = format!("embed:{}", py_str(event.get("id")));
                self.resolve(&key, event);
            }
            "counted" | "count_failed" => {
                let key = format!("count:{}", py_str(event.get("id")));
                self.resolve(&key, event);
            }
            "loaded" | "load_failed" => self.resolve("load", event),
            "hello" | "bye" => {
                let key = kind.to_string();
                self.resolve(&key, event);
            }
            _ => {}
        }
    }

    async fn read_events(self: Arc<Self>, receiver: tokio::net::unix::pipe::Receiver) {
        let mut reader = BufReader::with_capacity(64 * 1024, receiver);
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line_limited(&mut reader, &mut line, MAX_EVENT_LINE).await {
                Ok(0) => break,
                Ok(_) => self.dispatch(&line),
                Err(err) => {
                    log::error!("engine.event_pipe_error error={err}");
                    break;
                }
            }
        }
        self.on_exit().await;
    }

    fn try_reap(&self) -> Option<Option<i64>> {
        let mut state = self.state();
        let child = state.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(exit_code(status)),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }

    async fn reap_within(&self, limit: Duration) -> Option<Option<i64>> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(code) = self.try_reap() {
                return Some(code);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(REAP_POLL).await;
        }
    }

    async fn on_exit(&self) {
        let has_child = self.state().child.is_some();
        let mut returncode: Option<i64> = None;
        if has_child {
            match self.reap_within(EXIT_WAIT).await {
                Some(code) => returncode = code,
                None => {
                    // Event pipe closed but the process lingers: make sure it dies.
                    if let Some(child) = self.state().child.as_mut() {
                        let _ = child.start_kill();
                    }
                    returncode = self.reap_within(KILL_WAIT).await.flatten();
                }
            }
        }
        self.exited.send_replace(true);
        let (waiters, streams, expected, detail, pid) = {
            let mut state = self.state();
            let waiters: Vec<_> = state.waiters.drain().map(|(_, tx)| tx).collect();
            let streams: Vec<_> = state.streams.values().cloned().collect();
            (
                waiters,
                streams,
                state.expected_exit,
                state.exit_detail.clone(),
                state.pid,
            )
        };
        let crash = LaiError::model_crashed("the engine process exited unexpectedly")
            .detail("returncode", returncode)
            .detail("detail", detail.clone());
        for tx in waiters {
            let _ = tx.send(Err(crash.clone()));
        }
        for tx in streams {
            let _ = tx.send(StreamItem::Crash);
        }
        *self.stdin.lock().await = None;
        let handler = self
            .exit_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let (Some(handler), Some(pid)) = (handler, pid) {
            let detail = if expected {
                detail
            } else {
                format!(
                    "engine process exited unexpectedly (returncode {})",
                    returncode.map_or_else(|| "None".to_string(), |c| c.to_string())
                )
            };
            handler(EngineExit {
                pid,
                returncode,
                expected,
                detail,
            });
        }
    }

    fn kill(&self, reason: &str) {
        let mut state = self.state();
        if !state.started || state.child.is_none() || self.is_exited() {
            return;
        }
        state.expected_exit = true;
        state.exit_detail = reason.to_string();
        if let Some(child) = state.child.as_mut() {
            let _ = child.start_kill();
        }
    }

    async fn wait_exited(&self) {
        let mut rx = self.exited.subscribe();
        let _ = rx.wait_for(|exited| *exited).await;
    }

    async fn shutdown(&self, timeout: f64) {
        {
            let mut state = self.state();
            if !state.started || state.child.is_none() || self.is_exited() {
                return;
            }
            state.expected_exit = true;
            state.exit_detail = "unloaded".into();
        }
        let _ = self.send(json!({"op": "shutdown"})).await;
        if tokio::time::timeout(duration_secs(timeout), self.wait_exited())
            .await
            .is_err()
        {
            self.kill("did not stop in time");
            self.wait_exited().await;
        }
    }

    async fn count(&self, body: Map<String, Value>) -> LaiResult<Event> {
        let count_id = Uuid::new_v4().to_string();
        let key = format!("count:{count_id}");
        let rx = self.register_waiter(key.clone());
        let mut command = Map::new();
        command.insert("op".into(), json!("count"));
        command.insert("id".into(), json!(count_id));
        command.extend(body);
        let result = async {
            self.send(Value::Object(command)).await?;
            match wait_event(rx, COUNT_TIMEOUT).await {
                Ok(event) => Ok(event),
                Err(WaitError::Timeout) => Err(LaiError::model("counting tokens timed out")),
                Err(WaitError::Failed(err)) => Err(*err),
            }
        }
        .await;
        self.state().waiters.remove(&key);
        let event = result?;
        if event.get("ev").and_then(Value::as_str) == Some("count_failed") {
            return Err(LaiError::model("the engine could not count tokens")
                .detail("error", py_str(event.get("error"))));
        }
        Ok(event)
    }

    async fn drain_cancel(&self, gen_id: &str, rx: &mut mpsc::UnboundedReceiver<StreamItem>) {
        if self
            .send(json!({"op": "cancel", "id": gen_id}))
            .await
            .is_err()
        {
            return;
        }
        let _ = tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, async {
            while let Some(item) = rx.recv().await {
                match item {
                    StreamItem::Crash => return,
                    StreamItem::Event(event) => {
                        let kind = event.get("ev").and_then(Value::as_str);
                        if matches!(kind, Some("done" | "gen_failed")) {
                            return;
                        }
                    }
                }
            }
        })
        .await;
    }
}

/// Cancels an `embed` batch in the worker when its future is dropped (or fails) before the result.
struct EmbedGuard {
    inner: Arc<Inner>,
    id: String,
    armed: bool,
}

impl Drop for EmbedGuard {
    fn drop(&mut self) {
        if !self.armed || !self.inner.alive() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let id = std::mem::take(&mut self.id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = inner.send(json!({"op": "cancel", "id": id})).await;
            });
        }
    }
}

/// Kills the worker when a `load` is abandoned midway (cancelled or failed).
struct LoadGuard {
    inner: Arc<Inner>,
    armed: bool,
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        if self.armed {
            // Cancelled: never leave a half-loaded engine behind.
            self.inner.kill("load aborted");
        }
    }
}

/// Owns one generation's event queue. Dropped before the final event (consumer went away: client
/// cancel, timeout, sleep), it cancels the generation and drains the queue in the background so
/// the next generation does not find the engine busy (`generate` waits for pending drains).
struct GenGuard {
    inner: Arc<Inner>,
    gen_id: String,
    rx: Option<mpsc::UnboundedReceiver<StreamItem>>,
    finished: bool,
    runtime: tokio::runtime::Handle,
}

impl Drop for GenGuard {
    fn drop(&mut self) {
        let inner = Arc::clone(&self.inner);
        let gen_id = std::mem::take(&mut self.gen_id);
        match self.rx.take() {
            Some(mut rx) if !self.finished && inner.alive() => {
                inner.drains.send_modify(|n| *n += 1);
                self.runtime.spawn(async move {
                    inner.drain_cancel(&gen_id, &mut rx).await;
                    inner.remove_stream(&gen_id);
                    inner.drains.send_modify(|n| *n = n.saturating_sub(1));
                });
            }
            _ => inner.remove_stream(&gen_id),
        }
    }
}

struct GenState {
    guard: GenGuard,
    id: Uuid,
    done: bool,
}

/// How a queue item ends the stream: not at all, with the engine idle again (final event or crash),
/// or with the engine possibly still busy (an event the host could not read).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    No,
    Finished,
    Unfinished,
}

/// Map one queue item to a chunk or an error.
fn convert(id: Uuid, item: Option<StreamItem>) -> (LaiResult<GenerationChunk>, Ending) {
    let event = match item {
        None | Some(StreamItem::Crash) => {
            return (
                Err(LaiError::model_crashed(
                    "the engine process exited during generation",
                )),
                Ending::Finished,
            )
        }
        Some(StreamItem::Event(event)) => event,
    };
    match event.get("ev").and_then(Value::as_str) {
        Some("chunk") => match event.get("text") {
            Some(text) => (
                Ok(GenerationChunk {
                    id,
                    text: py_str(Some(text)),
                    finished: false,
                    finish_reason: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                }),
                Ending::No,
            ),
            None => (Err(invalid_event()), Ending::Unfinished),
        },
        Some("done") => {
            let reason = event
                .get("finish_reason")
                .and_then(Value::as_str)
                .and_then(|r| r.parse::<FinishReason>().ok());
            let prompt = py_int(event.get("prompt_tokens"));
            let completion = py_int(event.get("completion_tokens"));
            match (reason, prompt, completion) {
                (Some(reason), Some(prompt), Some(completion)) => (
                    Ok(GenerationChunk {
                        id,
                        text: String::new(),
                        finished: true,
                        finish_reason: Some(reason),
                        prompt_tokens: Some(prompt),
                        completion_tokens: Some(completion),
                    }),
                    Ending::Finished,
                ),
                _ => (Err(invalid_event()), Ending::Unfinished),
            }
        }
        _ => {
            let code = event.get("code").and_then(Value::as_str);
            let message = if truthy(event.get("error")) {
                py_str(event.get("error"))
            } else {
                "generation failed".to_string()
            };
            let err = match code {
                Some("CONTEXT_OVERFLOW") => LaiError::context_overflow(message),
                Some("CONFLICT") => LaiError::conflict(message),
                Some("MODEL_NOT_LOADED") => LaiError::model_not_loaded(message),
                _ => LaiError::model("the engine failed while generating").detail("error", message),
            };
            (Err(err), Ending::Finished)
        }
    }
}

/// One engine worker process holding one model. Created per load, discarded after unload or crash.
/// Dropping the last handle closes the worker's stdin, which makes the worker exit.
pub struct SubprocessEngineHost {
    inner: Arc<Inner>,
}

impl SubprocessEngineHost {
    pub fn new(config: EngineHostConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State {
                    started: false,
                    pid: None,
                    child: None,
                    waiters: HashMap::new(),
                    streams: HashMap::new(),
                    expected_exit: false,
                    exit_detail: "engine process exited".into(),
                }),
                stdin: tokio::sync::Mutex::new(None),
                exited: watch::Sender::new(false),
                exit_handler: Mutex::new(None),
                drains: watch::Sender::new(0),
            }),
        }
    }

    /// Resolves once the worker has exited and every waiter has been failed.
    pub async fn wait_exited(&self) {
        self.inner.wait_exited().await;
    }
}

impl Drop for SubprocessEngineHost {
    fn drop(&mut self) {
        // Like the core process going away: EOF on stdin makes the worker exit.
        if let Ok(mut slot) = self.inner.stdin.try_lock() {
            *slot = None;
        }
    }
}

#[async_trait]
impl EngineHost for SubprocessEngineHost {
    fn pid(&self) -> Option<i64> {
        self.inner.state().pid
    }

    fn alive(&self) -> bool {
        self.inner.alive()
    }

    async fn load(&self, spec: EngineLoadSpec) -> LaiResult<EngineInfo> {
        spec.options.validate()?;
        let options = spec.options.for_engine(spec.engine);
        let inner = &self.inner;
        let hello = inner.spawn()?;
        let pid = inner.state().pid.unwrap_or_default();
        let load_timeout = inner.config.load_timeout;
        let mut guard = LoadGuard {
            inner: Arc::clone(inner),
            armed: true,
        };
        let outcome: Result<Event, WaitError> = async {
            wait_event(hello, HELLO_TIMEOUT).await?;
            let loaded = inner.register_waiter("load".into());
            inner
                .send(json!({
                    "op": "load",
                    "engine": spec.engine.as_str(),
                    "path": spec.path,
                    "context_length": spec.context_length,
                    "memory_limit_bytes": spec.memory_limit_bytes,
                    "mode": if spec.embedding { "embedding" } else { "generate" },
                    "options": options,
                }))
                .await?;
            wait_event(loaded, duration_secs(load_timeout)).await
        }
        .await;
        guard.armed = false;
        let event = match outcome {
            Ok(event) => event,
            Err(WaitError::Timeout) => {
                inner.kill("load timed out");
                return Err(LaiError::model_load("loading the model timed out")
                    .detail("timeout_s", load_timeout));
            }
            Err(WaitError::Failed(err)) => {
                inner.kill("load aborted");
                return Err(*err);
            }
        };
        if event.get("ev").and_then(Value::as_str) == Some("load_failed") {
            inner.shutdown(5.0).await;
            return Err(LaiError::model_load("the engine could not load the model")
                .detail("error", py_str(event.get("error"))));
        }
        let (Some(load_seconds), Some(context_length)) = (
            py_float(event.get("load_seconds")),
            py_int(event.get("context_length")),
        ) else {
            inner.kill("load aborted");
            return Err(invalid_event());
        };
        Ok(EngineInfo {
            pid,
            load_seconds,
            context_length,
            constrains_json: truthy(event.get("constrains_json")),
            dimensions: py_int(event.get("dimensions")),
            pooling: event
                .get("pooling")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    async fn generate(&self, request: GenerationRequest) -> LaiResult<ChunkStream> {
        let inner = &self.inner;
        // An abandoned generation is still being cancelled: wait until the engine is idle, but
        // not forever. If the drain does not finish in time, fail with a retryable error instead
        // of sending `generate` to an engine that is still busy (M-6).
        let mut drains = inner.drains.subscribe();
        let drain_wait = CANCEL_DRAIN_TIMEOUT + Duration::from_secs(1);
        if tokio::time::timeout(drain_wait, drains.wait_for(|n| *n == 0))
            .await
            .is_err()
        {
            return Err(LaiError::resource_exhausted(
                "the engine is still cancelling the previous generation; try again",
            )
            .detail("timeout_s", drain_wait.as_secs_f64()));
        }

        let gen_id = request.id.to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut state = inner.state();
            if state.streams.contains_key(&gen_id) {
                return Err(LaiError::conflict("duplicate generation id"));
            }
            state.streams.insert(gen_id.clone(), tx);
        }
        let mut guard = GenGuard {
            inner: Arc::clone(inner),
            gen_id: gen_id.clone(),
            rx: Some(rx),
            finished: false,
            runtime: tokio::runtime::Handle::current(),
        };
        let messages = serde_json::to_value(&request.messages)
            .map_err(|e| LaiError::internal(e.to_string()))?;
        let sent = inner
            .send(json!({
                "op": "generate",
                "id": gen_id,
                "messages": messages,
                "temperature": request.temperature,
                "top_p": request.top_p,
                "top_k": request.top_k,
                "max_tokens": request.max_tokens,
                "json_schema": request.json_schema,
                "pace_ms": request.pace_ms.clamp(0, MAX_TOKEN_PAUSE_MS),
                "duty_percent": request.duty_percent.clamp(1, 100),
                "state_dir": request.state_dir,
            }))
            .await;
        if let Err(err) = sent {
            guard.finished = true;
            return Err(err);
        }
        let state = GenState {
            guard,
            id: request.id,
            done: false,
        };
        let stream = futures::stream::unfold(state, |mut st| async move {
            if st.done {
                return None;
            }
            let item = match st.guard.rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => None,
            };
            let (result, ending) = convert(st.id, item);
            if ending != Ending::No {
                st.done = true;
                // An unreadable event may leave the engine busy: then the guard cancels it.
                st.guard.finished = ending == Ending::Finished;
            }
            Some((result, st))
        });
        Ok(Box::pin(stream))
    }

    async fn cancel(&self, generation_id: Uuid) {
        if self.inner.alive() {
            let _ = self
                .inner
                .send(json!({"op": "cancel", "id": generation_id.to_string()}))
                .await;
        }
    }

    async fn set_pace(&self, generation_id: Uuid, pace_ms: i64, duty_percent: i64) {
        if self.inner.alive() {
            let _ = self
                .inner
                .send(json!({
                    "op": "pace",
                    "id": generation_id.to_string(),
                    "pace_ms": pace_ms.clamp(0, MAX_TOKEN_PAUSE_MS),
                    "duty_percent": duty_percent.clamp(1, 100),
                }))
                .await;
        }
    }

    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        let mut body = Map::new();
        body.insert(
            "messages".into(),
            serde_json::to_value(&messages).map_err(|e| LaiError::internal(e.to_string()))?,
        );
        let event = self.inner.count(body).await?;
        py_int(event.get("tokens")).ok_or_else(invalid_event)
    }

    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = Map::new();
        body.insert("texts".into(), json!(texts));
        let event = self.inner.count(body).await?;
        let Some(Value::Array(counts)) = event.get("counts") else {
            return Err(invalid_event());
        };
        counts
            .iter()
            .map(|n| py_int(Some(n)).ok_or_else(invalid_event))
            .collect()
    }

    async fn embed(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let inner = &self.inner;
        let embed_id = Uuid::new_v4().to_string();
        let key = format!("embed:{embed_id}");
        let rx = inner.register_waiter(key.clone());
        // A batch of short memories takes milliseconds; a cold Metal pipeline or a long text a few
        // seconds. Generous, so only a wedged engine times out.
        let timeout = EMBED_TIMEOUT + Duration::from_millis(500) * texts.len() as u32;
        let wanted = texts.len();
        let mut guard = EmbedGuard {
            inner: Arc::clone(inner),
            id: embed_id.clone(),
            armed: true,
        };
        let result = async {
            inner
                .send(json!({"op": "embed", "id": embed_id, "texts": texts}))
                .await?;
            match wait_event(rx, timeout).await {
                Ok(event) => Ok(event),
                Err(WaitError::Timeout) => Err(LaiError::model("embedding timed out")
                    .detail("timeout_s", timeout.as_secs_f64())),
                Err(WaitError::Failed(err)) => Err(*err),
            }
        }
        .await;
        inner.state().waiters.remove(&key);
        let event = match result {
            Ok(event) => {
                guard.armed = false;
                event
            }
            Err(err) => return Err(err),
        };
        if event.get("ev").and_then(Value::as_str) == Some("embed_failed") {
            if truthy(event.get("cancelled")) {
                return Err(LaiError::cancelled("embedding cancelled"));
            }
            return Err(LaiError::model("the engine could not embed the texts")
                .detail("error", py_str(event.get("error"))));
        }
        let Some(Value::Array(vectors)) = event.get("vectors") else {
            return Err(invalid_event());
        };
        if vectors.len() != wanted {
            return Err(invalid_event());
        }
        vectors
            .iter()
            .map(|v| match v {
                Value::Array(xs) => xs
                    .iter()
                    .map(|x| {
                        x.as_f64()
                            .filter(|f| f.is_finite())
                            .ok_or_else(invalid_event)
                    })
                    .collect(),
                _ => Err(invalid_event()),
            })
            .collect()
    }

    async fn shutdown(&self, timeout: f64) {
        self.inner.shutdown(timeout).await;
    }

    fn kill(&self, reason: &str) {
        self.inner.kill(reason);
    }

    fn resident_bytes(&self) -> Option<i64> {
        if !self.inner.alive() {
            return None;
        }
        let pid = self.inner.state().pid?;
        (self.inner.config.footprint)(pid)
    }

    fn set_exit_handler(&self, handler: ExitHandler) {
        *self
            .inner
            .exit_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::from(handler));
    }
}

/// Creates a fresh [`SubprocessEngineHost`] per load.
pub struct SubprocessEngineHostFactory {
    config: EngineHostConfig,
}

impl SubprocessEngineHostFactory {
    pub fn new(config: EngineHostConfig) -> Self {
        Self { config }
    }
}

impl EngineHostFactory for SubprocessEngineHostFactory {
    fn create(&self) -> Arc<dyn EngineHost> {
        Arc::new(SubprocessEngineHost::new(self.config.clone()))
    }
}

/// Highest descriptor number (exclusive) the worker may have inherited: the soft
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
