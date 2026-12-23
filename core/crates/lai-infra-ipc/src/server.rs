//! Authenticated Unix-domain-socket IPC server.
//!
//! Security model
//! --------------
//! * Listens **only** on a Unix domain socket; no TCP/IP listener exists.
//! * The socket lives in a private `0700` run directory (which keeps other users out even
//!   before the chmod) and is `chmod 0600` right after binding. The process-wide umask is never
//!   touched, so concurrent threads creating files are not affected.
//! * Every connection is checked with kernel peer credentials and must belong to the allowed uid
//!   (the server's own effective uid).
//! * The first frame must be `auth.hello` carrying the per-launch random token (constant-time
//!   comparison). Anything else closes the connection.
//!
//! Request semantics
//! -----------------
//! * Each request runs in its own tokio task with a deadline (`timeout_ms` or the configured
//!   default, capped by `max_timeout_ms`). At the deadline the handler future is dropped.
//! * `request.cancel` cancels the target; the target answers `CANCELLED` and the cancel itself is
//!   acknowledged with `request.cancel_ack`.
//! * On shutdown the server stops accepting, rejects new requests with `SHUTTING_DOWN`, waits
//!   `drain_timeout_ms` for in-flight requests, then cancels the rest (they answer
//!   `SHUTTING_DOWN`).

use std::collections::HashMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::JsonMap;
use lai_contracts::config::IPCConfig;
use lai_contracts::correlation::Correlation;
use lai_contracts::dispatch::{EventSink, RequestContext, RequestDispatcher};
use lai_contracts::errors::{ErrorCode, ErrorKind, LaiError, LaiResult};
use lai_contracts::ipc::{
    error_response, error_response_from_error, internal_error_response, AuthOkPayload,
    CancelAckPayload, ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage,
    PROTOCOL_VERSION,
};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::security::{PeerIdentity, PeerVerifier};
use lai_infrastructure::correlation;
use lai_infrastructure::logging::{log_event, log_exception, ExceptionInfo};
use lai_platform::paths::current_euid;
use log::Level;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auth_token::{
    constant_time_eq, generate_token, remove_token_file, write_token_file, SecretToken,
};
use crate::codec::{encode_message, IpcCodec};
use crate::framing::{encode_frame, read_frame, FrameError};

const LOGGER: &str = "lai_core.infrastructure.ipc.server";
const ACTOR: &str = "ipc_server";
/// How long `stop` waits for connection handlers to finish before aborting them.
const HANDLER_STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long writing one frame to one client may take before that client is closed (a stalled UI
/// must not hold up event delivery to everyone else or shutdown).
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Called with the connection id after a connection closed.
pub type DisconnectListener = Arc<dyn Fn(Uuid) -> BoxFuture<'static, ()> + Send + Sync>;

fn log(level: Level, event: &str, fields: JsonMap) {
    log_event(LOGGER, level, event, fields);
}

macro_rules! fields {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut map = JsonMap::new();
        $( map.insert(($key).to_string(), serde_json::json!($value)); )*
        map
    }};
}

// --------------------------------------------------------------------------- in-flight requests

#[derive(Default)]
struct FlightState {
    cancel_reason: Option<ErrorCode>,
    responding: bool,
    done: bool,
}

struct InFlight {
    request_id: Uuid,
    state: Mutex<FlightState>,
    cancel_tx: watch::Sender<Option<ErrorCode>>,
    done_tx: watch::Sender<bool>,
}

impl InFlight {
    fn new(request_id: Uuid) -> Self {
        Self {
            request_id,
            state: Mutex::new(FlightState::default()),
            cancel_tx: watch::channel(None).0,
            done_tx: watch::channel(false).0,
        }
    }

    fn responding(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .responding
    }

    fn is_done(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).done
    }

    /// Client cancel: only a running request that is not yet answering and not already cancelled.
    fn cancel_by_client(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.done || st.responding || st.cancel_reason.is_some() {
            return false;
        }
        st.cancel_reason = Some(ErrorCode::Cancelled);
        self.cancel_tx.send_replace(Some(ErrorCode::Cancelled));
        true
    }

    /// Shutdown / disconnect: interrupt unless the response is already being sent.
    fn abort(&self, reason: ErrorCode, overwrite: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.done || st.responding {
            return;
        }
        let reason = match (overwrite, st.cancel_reason) {
            (false, Some(existing)) => existing,
            _ => reason,
        };
        st.cancel_reason = Some(reason);
        self.cancel_tx.send_replace(Some(reason));
    }

    fn finish(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).done = true;
        self.done_tx.send_replace(true);
    }

    async fn wait_done(&self) {
        let mut rx = self.done_tx.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }
}

// --------------------------------------------------------------------------- connections

struct Session {
    session_id: Uuid,
    client_name: String,
}

struct Connection {
    id: Uuid,
    peer: PeerIdentity,
    writer: AsyncMutex<Option<OwnedWriteHalf>>,
    session: Mutex<Option<Session>>,
    inflight: Mutex<HashMap<Uuid, Arc<InFlight>>>,
    /// True once `auth.ok` has been written (broadcast events never precede it).
    authenticated: AtomicBool,
    closed_tx: watch::Sender<bool>,
}

impl Connection {
    fn is_closing(&self) -> bool {
        *self.closed_tx.borrow()
    }

    fn close(&self) {
        self.closed_tx.send_replace(true);
    }

    fn session_id(&self) -> Option<Uuid> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.session_id)
    }

    async fn write(&self, frame: &[u8]) -> std::io::Result<()> {
        let mut guard = self.writer.lock().await;
        let writer = guard
            .as_mut()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotConnected))?;
        writer.write_all(frame).await?;
        writer.flush().await
    }

    async fn shutdown_writer(&self) {
        if let Some(mut writer) = self.writer.lock().await.take() {
            let _ = writer.shutdown().await;
        }
    }
}

/// Why a connection's read loop ended early.
enum StreamEnd {
    Frame(FrameError),
    /// Writing to the peer failed (Python `ConnectionError`).
    Io,
}

impl From<FrameError> for StreamEnd {
    fn from(err: FrameError) -> Self {
        StreamEnd::Frame(err)
    }
}

/// `EventSink` bound to one in-flight request.
struct RequestEvents {
    server: Arc<Inner>,
    conn: Arc<Connection>,
    record: Arc<InFlight>,
}

#[async_trait]
impl EventSink for RequestEvents {
    async fn emit(&self, event: ServerEnvelope) {
        if self.record.responding() || event.request_id != self.record.request_id {
            return;
        }
        let _ = self.server.send(&self.conn, &event).await;
    }

    async fn publish(&self, event: ServerEnvelope) {
        self.server.broadcast(&event).await;
    }
}

// --------------------------------------------------------------------------- server

#[derive(Default)]
struct ServerState {
    token: Option<SecretToken>,
    accept_task: Option<JoinHandle<()>>,
    handler_tasks: Vec<JoinHandle<()>>,
}

struct Inner {
    socket_path: PathBuf,
    token_path: PathBuf,
    config: IPCConfig,
    dispatcher: Arc<dyn RequestDispatcher>,
    peer_verifier: Arc<dyn PeerVerifier>,
    audit: Arc<dyn AuditSink>,
    server_version: String,
    codec: Arc<IpcCodec>,
    lifecycle: AsyncMutex<()>,
    state: Mutex<ServerState>,
    connections: Mutex<HashMap<Uuid, Arc<Connection>>>,
    disconnect_listeners: Mutex<Vec<DisconnectListener>>,
    accepting: AtomicBool,
    draining: AtomicBool,
}

/// The core's IPC server (Python `UnixSocketIPCServer`), a lifecycle [`Component`].
pub struct UnixSocketIpcServer {
    inner: Arc<Inner>,
}

impl UnixSocketIpcServer {
    pub fn new(
        socket_path: impl Into<PathBuf>,
        token_path: impl Into<PathBuf>,
        config: IPCConfig,
        dispatcher: Arc<dyn RequestDispatcher>,
        peer_verifier: Arc<dyn PeerVerifier>,
        audit: Arc<dyn AuditSink>,
        server_version: impl Into<String>,
    ) -> Self {
        Self::with_codec(
            socket_path,
            token_path,
            config,
            dispatcher,
            peer_verifier,
            audit,
            server_version,
            IpcCodec::shared(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_codec(
        socket_path: impl Into<PathBuf>,
        token_path: impl Into<PathBuf>,
        config: IPCConfig,
        dispatcher: Arc<dyn RequestDispatcher>,
        peer_verifier: Arc<dyn PeerVerifier>,
        audit: Arc<dyn AuditSink>,
        server_version: impl Into<String>,
        codec: Arc<IpcCodec>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                socket_path: socket_path.into(),
                token_path: token_path.into(),
                config,
                dispatcher,
                peer_verifier,
                audit,
                server_version: server_version.into(),
                codec,
                lifecycle: AsyncMutex::new(()),
                state: Mutex::new(ServerState::default()),
                connections: Mutex::new(HashMap::new()),
                disconnect_listeners: Mutex::new(Vec::new()),
                accepting: AtomicBool::new(false),
                draining: AtomicBool::new(false),
            }),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.inner.socket_path
    }

    pub fn token_path(&self) -> &Path {
        &self.inner.token_path
    }

    pub fn connection_count(&self) -> usize {
        self.inner
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn is_serving(&self) -> bool {
        self.inner.is_serving()
    }

    /// Send an event to every authenticated connection (work that outlives its request).
    pub async fn broadcast(&self, event: &ServerEnvelope) {
        self.inner.broadcast(event).await;
    }

    /// Send an event to one authenticated connection. False if it is gone or the send failed.
    pub async fn send_to(&self, connection_id: Uuid, event: &ServerEnvelope) -> bool {
        self.inner.send_to(connection_id, event).await
    }

    /// Called with the connection id after a connection closed.
    pub fn add_disconnect_listener(&self, listener: DisconnectListener) {
        self.inner
            .disconnect_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    pub async fn start(&self) -> LaiResult<()> {
        Inner::start(&self.inner).await
    }

    pub async fn stop(&self) -> LaiResult<()> {
        self.inner.stop().await;
        Ok(())
    }

    pub async fn check_health(&self) -> HealthCheck {
        let serving = self.inner.is_serving();
        HealthCheck {
            healthy: serving,
            detail: Some(if serving {
                format!("{} connection(s)", self.connection_count())
            } else {
                "not serving".to_string()
            }),
        }
    }
}

impl Drop for UnixSocketIpcServer {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock() {
            if let Some(task) = state.accept_task.take() {
                task.abort();
            }
        }
        for conn in self
            .inner
            .connections
            .lock()
            .map(|c| c.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            conn.close();
        }
    }
}

#[async_trait]
impl Component for UnixSocketIpcServer {
    fn name(&self) -> &str {
        "ipc_server"
    }

    async fn start(&self) -> LaiResult<()> {
        UnixSocketIpcServer::start(self).await
    }

    async fn stop(&self) -> LaiResult<()> {
        UnixSocketIpcServer::stop(self).await
    }

    async fn check_health(&self) -> HealthCheck {
        UnixSocketIpcServer::check_health(self).await
    }
}

fn mode_text(mode: u32) -> String {
    format!("0o{:o}", mode & 0o7777)
}

impl Inner {
    fn max_frame(&self) -> usize {
        self.config.max_frame_bytes.max(0) as usize
    }

    fn is_serving(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept_task
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    // ------------------------------------------------------------------ lifecycle

    async fn start(this: &Arc<Self>) -> LaiResult<()> {
        let _guard = this.lifecycle.lock().await;
        if this
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept_task
            .is_some()
        {
            return Ok(());
        }
        this.verify_run_dir()?;
        this.remove_stale_socket()?;
        let token = generate_token();
        write_token_file(&this.token_path, &token)?;
        let listener = match this.bind() {
            Ok(listener) => listener,
            Err(err) => {
                let _ = fs::remove_file(&this.socket_path);
                remove_token_file(&this.token_path, &token);
                return Err(err);
            }
        };
        this.accepting.store(true, Ordering::SeqCst);
        this.draining.store(false, Ordering::SeqCst);
        let server = Arc::clone(this);
        let accept_task = tokio::spawn(async move { server.accept_loop(listener).await });
        {
            let mut state = this.state.lock().unwrap_or_else(|e| e.into_inner());
            state.token = Some(token);
            state.accept_task = Some(accept_task);
        }
        log(
            Level::Info,
            "ipc.listening",
            fields! {"socket" => this.socket_path.display().to_string()},
        );
        Ok(())
    }

    fn bind(&self) -> LaiResult<UnixListener> {
        // The socket is created inside the 0700 run directory, so no other user can reach it even
        // before the chmod below; no process-wide umask toggle (which raced other threads).
        let listener = UnixListener::bind(&self.socket_path).map_err(|e| {
            LaiError::lifecycle("could not bind the IPC socket")
                .detail("path", self.socket_path.display().to_string())
                .detail("error", e.to_string())
        })?;
        fs::set_permissions(&self.socket_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            LaiError::security_policy("could not set socket file mode")
                .detail("error", e.to_string())
        })?;
        self.verify_socket_file()?;
        Ok(listener)
    }

    async fn stop(&self) {
        let _guard = self.lifecycle.lock().await;
        let Some(accept_task) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept_task
            .take()
        else {
            return;
        };
        self.accepting.store(false, Ordering::SeqCst);
        self.draining.store(true, Ordering::SeqCst);
        accept_task.abort();
        let _ = accept_task.await;
        let _ = fs::remove_file(&self.socket_path);
        self.drain().await;
        let connections: Vec<Arc<Connection>> = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for conn in &connections {
            conn.close();
        }
        let handlers: Vec<JoinHandle<()>> = std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handler_tasks,
        );
        let deadline = tokio::time::Instant::now() + HANDLER_STOP_TIMEOUT;
        for mut handle in handlers {
            if tokio::time::timeout_at(deadline, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        let token = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token
            .take();
        if let Some(token) = token {
            remove_token_file(&self.token_path, &token);
        }
        log(Level::Info, "ipc.stopped", JsonMap::new());
    }

    async fn drain(&self) {
        let records: Vec<Arc<InFlight>> = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .flat_map(|c| {
                c.inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .filter(|r| !r.is_done())
            .collect();
        if records.is_empty() {
            return;
        }
        log(
            Level::Info,
            "ipc.draining",
            fields! {"inflight" => records.len()},
        );
        let wait_all = futures::future::join_all(records.iter().map(|r| r.wait_done()));
        let timeout = Duration::from_millis(self.config.drain_timeout_ms.max(0) as u64);
        if tokio::time::timeout(timeout, wait_all).await.is_ok() {
            return;
        }
        let pending: Vec<&Arc<InFlight>> = records.iter().filter(|r| !r.is_done()).collect();
        for record in &pending {
            record.abort(ErrorCode::ShuttingDown, true);
        }
        if !pending.is_empty() {
            log(
                Level::Warn,
                "ipc.drain_cancelled",
                fields! {"count" => pending.len()},
            );
            // Bounded wait as well: a handler that ignores cancellation cannot hang shutdown.
            let waiting = futures::future::join_all(pending.iter().map(|r| r.wait_done()));
            if tokio::time::timeout(HANDLER_STOP_TIMEOUT, waiting)
                .await
                .is_err()
            {
                let stuck = pending.iter().filter(|r| !r.is_done()).count();
                log(
                    Level::Warn,
                    "ipc.drain_abandoned",
                    fields! {"count" => stuck},
                );
            }
        }
    }

    // ------------------------------------------------------------------ filesystem checks

    fn verify_run_dir(&self) -> LaiResult<()> {
        let run_dir = self.socket_path.parent().unwrap_or(Path::new("/"));
        let not_ours = || LaiError::security_policy("run directory is not a directory owned by us");
        let st = fs::symlink_metadata(run_dir).map_err(|_| not_ours())?;
        if !st.is_dir() || st.uid() != current_euid() {
            return Err(not_ours());
        }
        if st.mode() & 0o077 != 0 {
            return Err(LaiError::security_policy(
                "run directory must not be accessible by group/others",
            )
            .detail("mode", mode_text(st.mode())));
        }
        Ok(())
    }

    fn remove_stale_socket(&self) -> LaiResult<()> {
        let st = match fs::symlink_metadata(&self.socket_path) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(
                    LaiError::security_policy("socket path could not be inspected")
                        .detail("path", self.socket_path.display().to_string())
                        .detail("error", e.to_string()),
                )
            }
        };
        if !st.file_type().is_socket() {
            return Err(
                LaiError::security_policy("socket path exists and is not a socket")
                    .detail("path", self.socket_path.display().to_string()),
            );
        }
        match std::os::unix::net::UnixStream::connect(&self.socket_path) {
            Err(_) => {
                let _ = fs::remove_file(&self.socket_path);
                Ok(())
            }
            Ok(_) => Err(LaiError::lifecycle(
                "another server is listening on the socket",
            )),
        }
    }

    fn verify_socket_file(&self) -> LaiResult<()> {
        let st = fs::symlink_metadata(&self.socket_path)
            .map_err(|_| LaiError::security_policy("socket file has unexpected type or owner"))?;
        if !st.file_type().is_socket() || st.uid() != current_euid() {
            return Err(LaiError::security_policy(
                "socket file has unexpected type or owner",
            ));
        }
        if st.mode() & 0o7777 != 0o600 {
            return Err(LaiError::security_policy("socket file mode is not 0600")
                .detail("mode", mode_text(st.mode())));
        }
        Ok(())
    }

    // ------------------------------------------------------------------ connections

    async fn accept_loop(self: Arc<Self>, listener: UnixListener) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let server = Arc::clone(&self);
                    let handle = tokio::spawn(async move { server.handle_client(stream).await });
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.handler_tasks.retain(|h| !h.is_finished());
                    state.handler_tasks.push(handle);
                }
                Err(e) => {
                    log(
                        Level::Warn,
                        "ipc.accept_failed",
                        fields! {"error" => e.to_string()},
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    async fn audit_safe(&self, event: AuditEvent) {
        let result = AssertUnwindSafe(self.audit.record(event))
            .catch_unwind()
            .await;
        let failure = match result {
            Ok(Ok(())) => return,
            Ok(Err(err)) => ExceptionInfo::from_lai_error(&err),
            Err(_) => ExceptionInfo::new("panic", "audit sink panicked"),
        };
        log_exception(LOGGER, "ipc.audit_failed", &failure, None);
    }

    async fn handle_client(self: Arc<Self>, stream: UnixStream) {
        let conn_id = Uuid::new_v4();
        let scope = Correlation {
            request_id: None,
            connection_id: Some(conn_id.to_string()),
        };
        correlation::scope(scope, self.handle_client_inner(conn_id, stream)).await;
    }

    async fn handle_client_inner(self: &Arc<Self>, conn_id: Uuid, stream: UnixStream) {
        let peer = match self.peer_verifier.verify(stream.as_raw_fd()) {
            Ok(peer) => peer,
            Err(exc) => {
                log(Level::Warn, "ipc.peer_rejected", exc.details.clone());
                self.audit_safe(
                    AuditEvent::new("ipc.peer_rejected", ACTOR, AuditOutcome::Denied)
                        .with_details(exc.details.clone()),
                )
                .await;
                self.write_and_close(stream, &error_response_from_error(None, &exc))
                    .await;
                return;
            }
        };
        if !self.accepting.load(Ordering::SeqCst) {
            let response = error_response(
                None,
                ErrorCode::ShuttingDown,
                "server is shutting down",
                None,
            );
            self.write_and_close(stream, &response).await;
            return;
        }
        let (mut reader, writer) = stream.into_split();
        let conn = Arc::new(Connection {
            id: conn_id,
            peer,
            writer: AsyncMutex::new(Some(writer)),
            session: Mutex::new(None),
            inflight: Mutex::new(HashMap::new()),
            authenticated: AtomicBool::new(false),
            closed_tx: watch::channel(false).0,
        });
        let admitted = {
            let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
            if connections.len() as i64 >= self.config.max_connections {
                false
            } else {
                connections.insert(conn_id, Arc::clone(&conn));
                true
            }
        };
        if !admitted {
            let response = error_response(
                None,
                ErrorCode::ResourceExhausted,
                "too many connections",
                None,
            );
            self.send_safe(&conn, &response).await;
            conn.shutdown_writer().await;
            return;
        }

        let result = async {
            if self.handshake(&conn, &mut reader).await? {
                self.serve(&conn, &mut reader).await?;
            }
            Ok::<(), StreamEnd>(())
        }
        .await;
        match result {
            Err(StreamEnd::Frame(FrameError::Protocol(exc)))
                if exc.is(ErrorKind::FrameTooLarge) =>
            {
                log(Level::Warn, "ipc.frame_too_large", exc.details.clone());
                self.send_safe(&conn, &error_response_from_error(None, &exc))
                    .await;
            }
            Err(StreamEnd::Frame(FrameError::Protocol(exc))) => {
                log(
                    Level::Warn,
                    "ipc.bad_stream",
                    fields! {"error" => exc.message},
                );
            }
            Err(StreamEnd::Frame(FrameError::Io(_))) | Err(StreamEnd::Io) | Ok(()) => {}
        }

        self.abort_inflight(&conn).await;
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&conn_id);
        let listeners: Vec<DisconnectListener> = self
            .disconnect_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            let _ = AssertUnwindSafe(listener(conn_id)).catch_unwind().await;
        }
        conn.close();
        conn.shutdown_writer().await;
        drop(reader);
        let session = conn
            .session_id()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "None".to_string());
        log(
            Level::Info,
            "ipc.connection_closed",
            fields! {"session_id" => session},
        );
    }

    async fn write_and_close(&self, mut stream: UnixStream, response: &ServerEnvelope) {
        if let Ok(frame) = encode_frame(&encode_message(response), self.max_frame()) {
            let _ = stream.write_all(&frame).await;
            let _ = stream.flush().await;
        }
        let _ = stream.shutdown().await;
    }

    /// Read a frame unless the server closes this connection first (then `None`).
    async fn read_or_closed(
        &self,
        conn: &Connection,
        reader: &mut OwnedReadHalf,
    ) -> Result<Option<Vec<u8>>, FrameError> {
        let mut closed = conn.closed_tx.subscribe();
        if *closed.borrow() {
            return Ok(None);
        }
        tokio::select! {
            frame = read_frame(reader, self.max_frame()) => frame,
            _ = closed.wait_for(|c| *c) => Ok(None),
        }
    }

    async fn handshake(
        &self,
        conn: &Arc<Connection>,
        reader: &mut OwnedReadHalf,
    ) -> Result<bool, StreamEnd> {
        let timeout = Duration::from_millis(self.config.handshake_timeout_ms.max(0) as u64);
        let frame = match tokio::time::timeout(timeout, self.read_or_closed(conn, reader)).await {
            Err(_) => {
                self.auth_failure(
                    conn,
                    None,
                    Some(ErrorCode::AuthRequired),
                    "handshake timed out",
                )
                .await;
                return Ok(false);
            }
            Ok(frame) => frame?,
        };
        let Some(frame) = frame else {
            return Ok(false);
        };
        let msg = match self.codec.decode_client_message(&frame) {
            Ok(msg) => msg,
            Err(exc) => {
                self.send_safe(conn, &error_response_from_error(exc.request_id, &exc))
                    .await;
                let reason = format!("invalid handshake: {}", exc.code);
                self.auth_failure(conn, exc.request_id, None, &reason).await;
                return Ok(false);
            }
        };
        let ClientMessage::AuthHello(hello) = &msg.message else {
            self.auth_failure(
                conn,
                Some(msg.request_id),
                Some(ErrorCode::AuthRequired),
                "first message must be auth.hello",
            )
            .await;
            return Ok(false);
        };
        let expected = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token
            .clone();
        let valid = expected.is_some_and(|token| {
            constant_time_eq(hello.token.as_bytes(), token.expose_secret().as_bytes())
        });
        if !valid {
            self.auth_failure(
                conn,
                Some(msg.request_id),
                Some(ErrorCode::AuthFailed),
                "invalid token",
            )
            .await;
            return Ok(false);
        }
        let session_id = Uuid::new_v4();
        *conn.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(Session {
            session_id,
            client_name: hello.client_name.clone(),
        });
        let ok = ServerEnvelope::response(
            msg.request_id,
            ServerMessage::AuthOk(AuthOkPayload {
                session_id,
                server_version: self.server_version.clone(),
                protocol_version: PROTOCOL_VERSION,
                max_frame_bytes: self.config.max_frame_bytes,
                default_timeout_ms: self.config.default_timeout_ms,
                max_timeout_ms: self.config.max_timeout_ms,
            }),
        );
        self.send(conn, &ok).await.map_err(|_| StreamEnd::Io)?;
        conn.authenticated.store(true, Ordering::SeqCst);
        log(
            Level::Info,
            "ipc.authenticated",
            fields! {
                "session_id" => session_id.to_string(),
                "client" => hello.client_name,
                "peer_pid" => conn.peer.pid,
            },
        );
        let mut event = AuditEvent::new("ipc.client_authenticated", ACTOR, AuditOutcome::Success)
            .with_request(Some(msg.request_id))
            .with_details(fields! {
                "client_name" => hello.client_name,
                "client_version" => hello.client_version,
                "peer_uid" => conn.peer.uid,
                "peer_pid" => conn.peer.pid,
            });
        event.session_id = Some(session_id);
        self.audit_safe(event).await;
        Ok(true)
    }

    async fn auth_failure(
        &self,
        conn: &Connection,
        request_id: Option<Uuid>,
        code: Option<ErrorCode>,
        reason: &str,
    ) {
        if let Some(code) = code {
            self.send_safe(conn, &error_response(request_id, code, reason, None))
                .await;
        }
        log(
            Level::Warn,
            "ipc.auth_failed",
            fields! {"reason" => reason, "peer_pid" => conn.peer.pid},
        );
        self.audit_safe(
            AuditEvent::new("ipc.auth_failed", ACTOR, AuditOutcome::Denied)
                .with_request(request_id)
                .with_details(fields! {
                    "reason" => reason,
                    "peer_uid" => conn.peer.uid,
                    "peer_pid" => conn.peer.pid,
                }),
        )
        .await;
    }

    async fn serve(
        self: &Arc<Self>,
        conn: &Arc<Connection>,
        reader: &mut OwnedReadHalf,
    ) -> Result<(), StreamEnd> {
        loop {
            let Some(frame) = self.read_or_closed(conn, reader).await? else {
                return Ok(());
            };
            let msg = match self.codec.decode_client_message(&frame) {
                Ok(msg) => msg,
                Err(exc) => {
                    log(
                        Level::Info,
                        "ipc.invalid_message",
                        fields! {"code" => exc.code.as_str()},
                    );
                    self.send(conn, &error_response_from_error(exc.request_id, &exc))
                        .await
                        .map_err(|_| StreamEnd::Io)?;
                    continue;
                }
            };
            let rid = msg.request_id;
            correlation::with_request_id(rid, self.route(conn, msg))
                .await
                .map_err(|_| StreamEnd::Io)?;
        }
    }

    async fn route(
        self: &Arc<Self>,
        conn: &Arc<Connection>,
        msg: ClientEnvelope,
    ) -> std::io::Result<()> {
        match &msg.message {
            ClientMessage::AuthHello(_) => {
                let response = error_response(
                    Some(msg.request_id),
                    ErrorCode::ProtocolViolation,
                    "already authenticated",
                    None,
                );
                self.send(conn, &response).await
            }
            ClientMessage::Cancel(payload) => {
                let target = payload.target_request_id;
                let record = conn
                    .inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&target)
                    .cloned();
                let cancelled = record.is_some_and(|r| r.cancel_by_client());
                log(
                    Level::Info,
                    "ipc.cancel",
                    fields! {"target" => target.to_string(), "cancelled" => cancelled},
                );
                let ack = ServerEnvelope::response(
                    msg.request_id,
                    ServerMessage::CancelAck(CancelAckPayload {
                        target_request_id: target,
                        cancelled,
                    }),
                );
                self.send(conn, &ack).await
            }
            _ => self.admit(conn, msg).await,
        }
    }

    async fn admit(
        self: &Arc<Self>,
        conn: &Arc<Connection>,
        msg: ClientEnvelope,
    ) -> std::io::Result<()> {
        let rid = msg.request_id;
        let reject = |code: ErrorCode, message: &str, details: Option<JsonMap>| {
            error_response(Some(rid), code, message, details)
        };
        if self.draining.load(Ordering::SeqCst) {
            let response = reject(ErrorCode::ShuttingDown, "server is shutting down", None);
            return self.send(conn, &response).await;
        }
        let timeout_ms = msg.timeout_ms.unwrap_or(self.config.default_timeout_ms);
        let record = {
            let mut inflight = conn.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if inflight.contains_key(&rid) {
                Err(reject(
                    ErrorCode::DuplicateRequestId,
                    "request_id already in flight",
                    None,
                ))
            } else if inflight.len() as i64 >= self.config.max_inflight_per_connection {
                Err(reject(
                    ErrorCode::ResourceExhausted,
                    "too many in-flight requests",
                    None,
                ))
            } else if timeout_ms > self.config.max_timeout_ms {
                Err(reject(
                    ErrorCode::ValidationFailed,
                    "timeout_ms exceeds server maximum",
                    Some(fields! {
                        "timeout_ms" => timeout_ms,
                        "max_timeout_ms" => self.config.max_timeout_ms,
                    }),
                ))
            } else {
                let record = Arc::new(InFlight::new(rid));
                inflight.insert(rid, Arc::clone(&record));
                Ok(record)
            }
        };
        let record = match record {
            Ok(record) => record,
            Err(response) => return self.send(conn, &response).await,
        };
        let (session_id, client_name) = {
            let session = conn.session.lock().unwrap_or_else(|e| e.into_inner());
            let session = session.as_ref().expect("admit runs after the handshake");
            (session.session_id, session.client_name.clone())
        };
        let ctx = RequestContext {
            connection_id: conn.id,
            session_id,
            request_id: rid,
            peer: conn.peer,
            client_name,
            timeout_ms,
        };
        let server = Arc::clone(self);
        let conn = Arc::clone(conn);
        correlation::spawn(async move { server.execute(conn, msg, ctx, record).await });
        Ok(())
    }

    async fn execute(
        self: Arc<Self>,
        conn: Arc<Connection>,
        msg: ClientEnvelope,
        ctx: RequestContext,
        record: Arc<InFlight>,
    ) {
        let rid = msg.request_id;
        let msg_type = msg.message_type();
        let started = Instant::now();
        let timeout_ms = ctx.timeout_ms;
        let events: Arc<dyn EventSink> = Arc::new(RequestEvents {
            server: Arc::clone(&self),
            conn: Arc::clone(&conn),
            record: Arc::clone(&record),
        });
        let mut cancel_rx = record.cancel_tx.subscribe();

        enum Outcome {
            Done(LaiResult<ServerEnvelope>),
            Crashed,
            TimedOut,
            Cancelled(ErrorCode),
        }
        let outcome = {
            let dispatch =
                AssertUnwindSafe(self.dispatcher.dispatch(msg, ctx, events)).catch_unwind();
            let deadline = Duration::from_millis(timeout_ms.max(0) as u64);
            tokio::select! {
                biased;
                reason = cancel_rx.wait_for(|r| r.is_some()) => match reason {
                    Ok(reason) => Outcome::Cancelled(reason.unwrap_or(ErrorCode::Cancelled)),
                    Err(_) => Outcome::Cancelled(ErrorCode::Cancelled),
                },
                result = tokio::time::timeout(deadline, dispatch) => match result {
                    Ok(Ok(result)) => Outcome::Done(result),
                    Ok(Err(_panic)) => Outcome::Crashed,
                    Err(_) => Outcome::TimedOut,
                },
            }
            // The handler future is dropped here: that is its cancellation.
        };

        let cancelled_response = |reason: ErrorCode| {
            let message = if reason == ErrorCode::Cancelled {
                "request cancelled by client"
            } else {
                "request aborted: server is shutting down"
            };
            error_response(Some(rid), reason, message, None)
        };
        let mut response = match outcome {
            Outcome::Cancelled(reason) => cancelled_response(reason),
            Outcome::TimedOut => {
                log(
                    Level::Warn,
                    "ipc.request_timeout",
                    fields! {"timeout_ms" => timeout_ms},
                );
                error_response(
                    Some(rid),
                    ErrorCode::Timeout,
                    "request deadline exceeded",
                    Some(fields! {"timeout_ms" => timeout_ms}),
                )
            }
            Outcome::Crashed => {
                log_exception(
                    LOGGER,
                    "ipc.handler_crashed",
                    &ExceptionInfo::new("panic", "request handler panicked"),
                    None,
                );
                internal_error_response(Some(rid))
            }
            Outcome::Done(Ok(response)) => response,
            Outcome::Done(Err(exc)) => {
                log(
                    Level::Info,
                    "ipc.request_failed",
                    fields! {"code" => exc.code.as_str()},
                );
                error_response_from_error(Some(rid), &exc)
            }
        };
        log(
            Level::Debug,
            "ipc.request_completed",
            fields! {
                "type" => msg_type,
                "response" => response.message_type(),
                "duration_ms" => (started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1000.0,
            },
        );
        if response.request_id != rid {
            log(
                Level::Error,
                "ipc.dispatcher_wrong_request_id",
                JsonMap::new(),
            );
            response = error_response(
                Some(rid),
                ErrorCode::InternalError,
                "An internal error occurred",
                None,
            );
        }
        {
            // A cancel acknowledged after the handler finished still wins (the client was told
            // `cancelled: true`).
            let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(reason) = st.cancel_reason {
                if !matches!(&response.message, ServerMessage::Error(p) if p.code == reason) {
                    response = cancelled_response(reason);
                }
            }
            st.responding = true;
        }
        self.send_safe(&conn, &response).await;
        conn.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rid);
        record.finish();
    }

    async fn abort_inflight(&self, conn: &Connection) {
        let records: Vec<Arc<InFlight>> = conn
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for record in &records {
            record.abort(ErrorCode::Cancelled, false);
        }
        futures::future::join_all(records.iter().map(|r| r.wait_done())).await;
    }

    // ------------------------------------------------------------------ writing

    fn frame_for(&self, message: &ServerEnvelope) -> Vec<u8> {
        match encode_frame(&encode_message(message), self.max_frame()) {
            Ok(frame) => frame,
            Err(_) => {
                log(Level::Error, "ipc.response_too_large", JsonMap::new());
                let fallback = error_response(
                    Some(message.request_id),
                    ErrorCode::InternalError,
                    "response exceeded frame limit",
                    None,
                );
                encode_frame(&encode_message(&fallback), self.max_frame())
                    .expect("an error response fits any frame limit")
            }
        }
    }

    async fn send(&self, conn: &Connection, message: &ServerEnvelope) -> std::io::Result<()> {
        let frame = self.frame_for(message);
        conn.write(&frame).await
    }

    async fn send_safe(&self, conn: &Connection, message: &ServerEnvelope) {
        if let Err(e) = self.send(conn, message).await {
            log(
                Level::Info,
                "ipc.send_failed",
                fields! {"error" => format!("{:?}", e.kind())},
            );
        }
    }

    async fn broadcast(&self, event: &ServerEnvelope) {
        let Ok(frame) = encode_frame(&encode_message(event), self.max_frame()) else {
            log(Level::Error, "ipc.event_too_large", JsonMap::new());
            return;
        };
        let connections: Vec<Arc<Connection>> = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for conn in connections {
            if !conn.authenticated.load(Ordering::SeqCst) || conn.is_closing() {
                continue;
            }
            // Each client gets its own bounded write: a stalled reader is closed instead of
            // blocking delivery to the others or the publishing task.
            match tokio::time::timeout(WRITE_TIMEOUT, conn.write(&frame)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    log(
                        Level::Info,
                        "ipc.broadcast_failed",
                        fields! {"error" => format!("{:?}", e.kind())},
                    );
                    conn.close();
                }
                Err(_) => {
                    log(Level::Warn, "ipc.broadcast_timeout", JsonMap::new());
                    conn.close();
                }
            }
        }
    }

    async fn send_to(&self, connection_id: Uuid, event: &ServerEnvelope) -> bool {
        let conn = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&connection_id)
            .cloned();
        let Some(conn) = conn else {
            return false;
        };
        if !conn.authenticated.load(Ordering::SeqCst) || conn.is_closing() {
            return false;
        }
        let Ok(frame) = encode_frame(&encode_message(event), self.max_frame()) else {
            log(Level::Error, "ipc.event_too_large", JsonMap::new());
            return false;
        };
        match tokio::time::timeout(WRITE_TIMEOUT, conn.write(&frame)).await {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                log(
                    Level::Info,
                    "ipc.send_failed",
                    fields! {"error" => format!("{:?}", e.kind())},
                );
                conn.close();
                false
            }
            Err(_) => {
                log(Level::Warn, "ipc.send_timeout", JsonMap::new());
                conn.close();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<UnixSocketIpcServer>();
    }

    #[test]
    fn client_cancel_only_once_and_not_while_responding() {
        let record = InFlight::new(Uuid::new_v4());
        assert!(record.cancel_by_client());
        assert!(!record.cancel_by_client());
        let record = InFlight::new(Uuid::new_v4());
        record
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .responding = true;
        assert!(!record.cancel_by_client());
        record.abort(ErrorCode::ShuttingDown, true);
        assert_eq!(
            record
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_reason,
            None
        );
    }
}
