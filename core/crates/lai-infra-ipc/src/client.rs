//! Async client for the core's IPC protocol (used by the CLI and tests).

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lai_contracts::base::utc_now;
use lai_contracts::errors::{ErrorCode, LaiError};
use lai_contracts::ipc::{
    response_type_for_request, AuthHelloPayload, AuthOkPayload, BackupResultPayload,
    CancelAckPayload, CancelPayload, ClientEnvelope, ClientMessage, EmptyPayload, ErrorPayload,
    HealthReportPayload, PingPayload, PongPayload, ServerEnvelope, ServerMessage,
};
use lai_contracts::security::PeerVerifier;
use lai_contracts::version::CORE_VERSION;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auth_token::SecretToken;
use crate::codec::{encode_message, IpcCodec};
use crate::framing::{encode_frame, read_frame, FrameError};

/// An `error` response received from the server (Python `RemoteError`).
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteError {
    pub request_id: Uuid,
    pub payload: ErrorPayload,
}

impl RemoteError {
    pub fn code(&self) -> ErrorCode {
        self.payload.code
    }
    pub fn message(&self) -> &str {
        &self.payload.message
    }
    /// The server's `retryable` flag (`remote_retryable`).
    pub fn remote_retryable(&self) -> bool {
        self.payload.retryable
    }
    /// As a [`LaiError`] carrying the remote code, message, details and request id.
    pub fn to_lai_error(&self) -> LaiError {
        LaiError::with_code(self.payload.code, self.payload.message.clone())
            .details(self.payload.details.clone())
            .request_id(self.request_id)
    }
}

/// Everything a client call can fail with.
#[derive(Debug)]
pub enum ClientError {
    /// The server answered with an `error` response.
    Remote(RemoteError),
    /// A local protocol / validation / security error (e.g. `PEER_REJECTED`, unexpected type).
    Lai(LaiError),
    /// The socket failed.
    Io(std::io::Error),
    /// The connection closed before the response arrived.
    Closed(String),
    /// No response within the caller's timeout.
    Timeout,
    /// The request id is already waiting for a response.
    DuplicateRequestId,
}

impl ClientError {
    /// The error code, when there is one (remote or local).
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            ClientError::Remote(e) => Some(e.code()),
            ClientError::Lai(e) => Some(e.code),
            _ => None,
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Remote(e) => write!(f, "{}: {}", e.code(), e.message()),
            ClientError::Lai(e) => write!(f, "{e}"),
            ClientError::Io(e) => write!(f, "{e}"),
            ClientError::Closed(why) => f.write_str(why),
            ClientError::Timeout => f.write_str("request timed out"),
            ClientError::DuplicateRequestId => f.write_str("request_id already pending"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<LaiError> for ClientError {
    fn from(err: LaiError) -> Self {
        ClientError::Lai(err)
    }
}

impl From<std::io::Error> for ClientError {
    fn from(err: std::io::Error) -> Self {
        ClientError::Io(err)
    }
}

/// Fail on `error` responses and on any type other than `expected` (Python `expect`).
pub fn expect(message: ServerEnvelope, expected: &str) -> Result<ServerEnvelope, ClientError> {
    if let ServerMessage::Error(payload) = message.message {
        return Err(ClientError::Remote(RemoteError {
            request_id: message.request_id,
            payload,
        }));
    }
    if message.message_type() != expected {
        return Err(ClientError::Lai(
            LaiError::protocol("unexpected response type")
                .code(ErrorCode::ProtocolViolation)
                .detail("type", message.message_type()),
        ));
    }
    Ok(message)
}

/// Callback for the events of one request.
pub type EventHandler = Arc<dyn Fn(ServerEnvelope) + Send + Sync>;

/// Options of [`IpcClient::connect`].
#[derive(Clone)]
pub struct ConnectOptions {
    pub client_name: String,
    pub client_version: String,
    /// Checks the server's kernel identity before the token is sent.
    pub server_verifier: Option<Arc<dyn PeerVerifier>>,
    pub max_frame_bytes: usize,
    pub handshake_timeout: Duration,
    pub codec: Option<Arc<IpcCodec>>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            client_name: "lai-cli".into(),
            client_version: CORE_VERSION.into(),
            server_verifier: None,
            max_frame_bytes: 1024 * 1024,
            handshake_timeout: Duration::from_secs(5),
            codec: None,
        }
    }
}

type Pending = Arc<Mutex<HashMap<Uuid, oneshot::Sender<Result<ServerEnvelope, String>>>>>;
type Handlers = Arc<Mutex<HashMap<Uuid, EventHandler>>>;

pub struct IpcClient {
    writer: AsyncMutex<OwnedWriteHalf>,
    max_frame_bytes: usize,
    pending: Pending,
    handlers: Handlers,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    unsolicited_rx: AsyncMutex<mpsc::UnboundedReceiver<ServerEnvelope>>,
    /// The server's `auth.ok` payload.
    pub auth: AuthOkPayload,
}

impl IpcClient {
    pub async fn connect(
        socket_path: &Path,
        token: &SecretToken,
        options: ConnectOptions,
    ) -> Result<IpcClient, ClientError> {
        let stream = UnixStream::connect(socket_path).await?;
        if let Some(verifier) = &options.server_verifier {
            verifier.verify(stream.as_raw_fd())?;
        }
        let codec = options.codec.clone().unwrap_or_else(IpcCodec::shared);
        let (mut reader, mut writer) = stream.into_split();
        let hello = ClientEnvelope::request(
            ClientMessage::AuthHello(AuthHelloPayload {
                token: token.expose_secret().to_string(),
                client_name: options.client_name.clone(),
                client_version: options.client_version.clone(),
            }),
            None,
        );
        let frame = encode_frame(&encode_message(&hello), options.max_frame_bytes)?;
        writer.write_all(&frame).await?;
        writer.flush().await?;
        let reply = tokio::time::timeout(
            options.handshake_timeout,
            read_frame(&mut reader, options.max_frame_bytes),
        )
        .await
        .map_err(|_| ClientError::Timeout)?;
        let frame = match reply {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                return Err(ClientError::Lai(
                    LaiError::protocol("server closed during handshake")
                        .code(ErrorCode::AuthFailed),
                ))
            }
            Err(FrameError::Protocol(e)) => return Err(ClientError::Lai(e)),
            Err(FrameError::Io(e)) => return Err(ClientError::Io(e)),
        };
        let auth = match expect(codec.decode_server_message(&frame)?, "auth.ok")?.message {
            ServerMessage::AuthOk(payload) => payload,
            _ => unreachable!("expect checked the type"),
        };
        let max_frame_bytes = auth.max_frame_bytes.max(0) as usize;

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let handlers: Handlers = Arc::new(Mutex::new(HashMap::new()));
        let (unsolicited_tx, unsolicited_rx) = mpsc::unbounded_channel();
        let reader_task = {
            let pending = Arc::clone(&pending);
            let handlers = Arc::clone(&handlers);
            tokio::spawn(async move {
                let error: Option<String> = loop {
                    let frame = match read_frame(&mut reader, max_frame_bytes).await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break None,
                        Err(e) => break Some(e.to_string()),
                    };
                    let message = match codec.decode_server_message(&frame) {
                        Ok(message) => message,
                        Err(e) => break Some(e.to_string()),
                    };
                    if message.is_event() {
                        let handler = handlers
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&message.request_id)
                            .cloned();
                        match handler {
                            Some(handler) => handler(message),
                            None => {
                                let _ = unsolicited_tx.send(message);
                            }
                        }
                        continue;
                    }
                    let waiter = pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&message.request_id);
                    match waiter {
                        Some(tx) => {
                            if let Err(Ok(message)) = tx.send(Ok(message)) {
                                let _ = unsolicited_tx.send(message);
                            }
                        }
                        None => {
                            let _ = unsolicited_tx.send(message);
                        }
                    }
                };
                let why = match error {
                    Some(e) => format!("connection closed: {e}"),
                    None => "connection closed".to_string(),
                };
                for (_, tx) in pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
                    let _ = tx.send(Err(why.clone()));
                }
            })
        };
        Ok(IpcClient {
            writer: AsyncMutex::new(writer),
            max_frame_bytes,
            pending,
            handlers,
            reader_task: Mutex::new(Some(reader_task)),
            unsolicited_rx: AsyncMutex::new(unsolicited_rx),
            auth,
        })
    }

    pub async fn send_frame(&self, payload: &[u8]) -> Result<(), ClientError> {
        let frame = encode_frame(payload, self.max_frame_bytes)?;
        let mut writer = self.writer.lock().await;
        writer.write_all(&frame).await?;
        writer.flush().await?;
        Ok(())
    }

    /// The next message that matched no waiting request (unsolicited events and responses).
    pub async fn next_unsolicited(&self) -> Option<ServerEnvelope> {
        self.unsolicited_rx.lock().await.recv().await
    }

    /// Send a request and wait for its terminal response; events go to `on_event`.
    pub async fn request(
        &self,
        message: &ClientEnvelope,
        timeout: Option<Duration>,
        on_event: Option<EventHandler>,
    ) -> Result<ServerEnvelope, ClientError> {
        let rid = message.request_id;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.contains_key(&rid) {
                return Err(ClientError::DuplicateRequestId);
            }
            pending.insert(rid, tx);
        }
        if let Some(handler) = on_event {
            self.handlers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(rid, handler);
        }
        let result = async {
            self.send_frame(&encode_message(message)).await?;
            let wait = async {
                match rx.await {
                    Ok(Ok(message)) => Ok(message),
                    Ok(Err(why)) => Err(ClientError::Closed(why)),
                    Err(_) => Err(ClientError::Closed("connection closed".into())),
                }
            };
            match timeout {
                Some(limit) => tokio::time::timeout(limit, wait)
                    .await
                    .map_err(|_| ClientError::Timeout)?,
                None => wait.await,
            }
        }
        .await;
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rid);
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rid);
        result
    }

    /// Build a request envelope with a fresh id and the current time.
    pub fn build(message: ClientMessage, timeout_ms: Option<i64>) -> ClientEnvelope {
        let mut envelope = ClientEnvelope::request(message, timeout_ms);
        envelope.timestamp = utc_now();
        envelope
    }

    /// Send `message` and return the successful response of the expected type.
    pub async fn call(
        &self,
        message: ClientMessage,
        timeout_ms: Option<i64>,
        on_event: Option<EventHandler>,
    ) -> Result<ServerEnvelope, ClientError> {
        let expected = response_type_for_request(message.message_type()).unwrap_or("error");
        let request = Self::build(message, timeout_ms);
        expect(self.request(&request, None, on_event).await?, expected)
    }

    pub fn build_ping(nonce: Option<String>, timeout_ms: Option<i64>) -> ClientEnvelope {
        Self::build(ClientMessage::Ping(PingPayload { nonce }), timeout_ms)
    }

    pub async fn ping(
        &self,
        nonce: Option<&str>,
        timeout_ms: Option<i64>,
    ) -> Result<PongPayload, ClientError> {
        let request = Self::build_ping(nonce.map(str::to_string), timeout_ms);
        match expect(self.request(&request, None, None).await?, "system.pong")?.message {
            ServerMessage::Pong(p) => Ok(p),
            _ => unreachable!(),
        }
    }

    pub async fn health(&self) -> Result<HealthReportPayload, ClientError> {
        match self
            .call(ClientMessage::Health(EmptyPayload {}), None, None)
            .await?
            .message
        {
            ServerMessage::HealthReport(p) => Ok(p),
            _ => unreachable!(),
        }
    }

    pub async fn backup(&self) -> Result<BackupResultPayload, ClientError> {
        match self
            .call(ClientMessage::Backup(EmptyPayload {}), None, None)
            .await?
            .message
        {
            ServerMessage::BackupResult(p) => Ok(p),
            _ => unreachable!(),
        }
    }

    pub async fn cancel(&self, target_request_id: Uuid) -> Result<CancelAckPayload, ClientError> {
        let message = ClientMessage::Cancel(CancelPayload { target_request_id });
        match self.call(message, None, None).await?.message {
            ServerMessage::CancelAck(p) => Ok(p),
            _ => unreachable!(),
        }
    }

    pub async fn close(&self) {
        let _ = self.writer.lock().await.shutdown().await;
        let task = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        if let Ok(mut task) = self.reader_task.lock() {
            if let Some(task) = task.take() {
                task.abort();
            }
        }
    }
}
