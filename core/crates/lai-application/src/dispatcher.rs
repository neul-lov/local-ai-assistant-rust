//! Routes validated requests to their handlers by client message type.
//!
//! Python registered handlers per request *class*; here a handler is registered per wire `type`
//! (`"system.ping"`, ...), which is the same thing since every class has exactly one type. A
//! handler receives the whole [`ClientEnvelope`]; use [`expect_payload!`](crate::expect_payload) to
//! take the typed payload out of it.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;

use lai_contracts::dispatch::{EventSink, RequestContext, RequestDispatcher};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope};

pub type HandlerFuture = BoxFuture<'static, LaiResult<ServerEnvelope>>;
/// A registered handler (streaming signature; plain handlers ignore the event sink).
pub type Handler =
    Arc<dyn Fn(ClientEnvelope, RequestContext, Arc<dyn EventSink>) -> HandlerFuture + Send + Sync>;

/// Take the payload of one `ClientMessage` variant out of an envelope, or fail with a
/// `PROTOCOL_VIOLATION` error (a handler was routed a message it was not registered for).
///
/// `let payload = expect_payload!(request, ClientMessage::Ping)?;`
#[macro_export]
macro_rules! expect_payload {
    ($envelope:expr, $variant:path) => {{
        let envelope: &::lai_contracts::ipc::ClientEnvelope = &$envelope;
        match &envelope.message {
            $variant(payload) => Ok(payload.clone()),
            other => Err(::lai_contracts::errors::LaiError::protocol(
                "handler received an unexpected message type",
            )
            .code(::lai_contracts::errors::ErrorCode::ProtocolViolation)
            .detail("type", other.message_type())
            .request_id(envelope.request_id)),
        }
    }};
}

/// `RequestDispatcher` implementation with explicit handler registration.
#[derive(Default)]
pub struct RequestRouter {
    handlers: RwLock<HashMap<&'static str, Handler>>,
}

impl RequestRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F, Fut>(&self, message_type: &str, handler: F) -> LaiResult<()>
    where
        F: Fn(ClientEnvelope, RequestContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = LaiResult<ServerEnvelope>> + Send + 'static,
    {
        let call: Handler = Arc::new(move |request, ctx, _events| handler(request, ctx).boxed());
        self.add(message_type, call)
    }

    /// Register a handler that may emit intermediate events before its response.
    pub fn register_streaming<F, Fut>(&self, message_type: &str, handler: F) -> LaiResult<()>
    where
        F: Fn(ClientEnvelope, RequestContext, Arc<dyn EventSink>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = LaiResult<ServerEnvelope>> + Send + 'static,
    {
        let call: Handler =
            Arc::new(move |request, ctx, events| handler(request, ctx, events).boxed());
        self.add(message_type, call)
    }

    fn add(&self, message_type: &str, handler: Handler) -> LaiResult<()> {
        let Some(known) = ClientMessage::TYPES.iter().find(|t| **t == message_type) else {
            return Err(LaiError::internal(format!(
                "unknown client message type {message_type}"
            )));
        };
        if matches!(*known, "auth.hello" | "request.cancel") {
            return Err(LaiError::internal(format!(
                "{message_type} is handled by the transport, not dispatched"
            )));
        }
        let mut handlers = self.handlers.write().unwrap_or_else(|e| e.into_inner());
        if handlers.contains_key(known) {
            return Err(LaiError::internal(format!(
                "handler already registered for {message_type}"
            )));
        }
        handlers.insert(known, handler);
        Ok(())
    }

    pub fn registered_types(&self) -> BTreeSet<&'static str> {
        self.handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect()
    }

    pub async fn dispatch(
        &self,
        request: ClientEnvelope,
        ctx: RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        let handler = self
            .handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(request.message_type())
            .cloned();
        let Some(handler) = handler else {
            return Err(LaiError::protocol("no handler for message type")
                .code(ErrorCode::UnknownMessageType)
                .detail("type", request.message_type())
                .request_id(request.request_id));
        };
        handler(request, ctx, events).await
    }
}

#[async_trait]
impl RequestDispatcher for RequestRouter {
    async fn dispatch(
        &self,
        request: ClientEnvelope,
        ctx: RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        RequestRouter::dispatch(self, request, ctx, events).await
    }
}
