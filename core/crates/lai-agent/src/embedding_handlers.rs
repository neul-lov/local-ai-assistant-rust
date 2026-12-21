//! IPC handlers for Phase 8.5: `memory.embeddings_status` and `memory.reindex_embeddings`.
//!
//! Both are user actions from the app (Settings → Memory). A reindex only (re)computes vectors of
//! memories the user already has: it changes no memory and needs no approval.

use std::sync::Arc;

use lai_application::dispatcher::RequestRouter;
use lai_application::embedding_reindex::EmbeddingReindexer;
use lai_application::expect_payload;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{MemoryEmbeddingsStatusPayload, ReindexAction};

use crate::handler_util::register_plain;

pub struct EmbeddingHandlers {
    reindexer: Arc<EmbeddingReindexer>,
}

impl EmbeddingHandlers {
    pub fn new(reindexer: Arc<EmbeddingReindexer>) -> Self {
        Self { reindexer }
    }

    /// Register this module's handlers on `router`, skipping types that already have one.
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "memory.embeddings_status" => embeddings_status,
            "memory.reindex_embeddings" => reindex_embeddings,
        });
        Ok(())
    }

    async fn respond(&self, request: &ClientEnvelope) -> LaiResult<ServerEnvelope> {
        let status = self
            .reindexer
            .status()
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryEmbeddingsStatusResult(MemoryEmbeddingsStatusPayload { status }),
        ))
    }

    pub async fn embeddings_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::MemoryEmbeddingsStatus)?;
        self.respond(request).await
    }

    pub async fn reindex_embeddings(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryReindexEmbeddings)?;
        let result = match p.action {
            ReindexAction::Start => self.reindexer.start(p.force).await.map(|_| ()),
            ReindexAction::Cancel => self.reindexer.cancel().await.map(|_| ()),
        };
        result.map_err(|e| e.request_id(request.request_id))?;
        self.respond(request).await
    }
}
