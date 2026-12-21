import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 8.5 through the app layer against the real core: `memory.embeddings_status` and
// `memory.reindex_embeddings` with no embedding model installed, and the two settings. The worker
// itself (a real engine process in embedding mode), its eviction for the chat model, Korean hybrid
// recall and reindex resume are covered in `lai-core/tests/e2e_embeddings.rs` and
// `lai-application/tests/test_embeddings.rs`.

@Suite("Phase 8.5 embeddings against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct Phase85EndToEndTests {
    @Test func embeddingsStatusSettingsAndReindex() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()

            await state.refreshEmbeddings()
            let status = try #require(state.embeddingsStatus)
            #expect(status.enabled)
            #expect(status.modelID == "qwen3-embedding-0.6b")
            #expect(status.model == nil)
            #expect(status.availableModels.isEmpty)
            #expect(status.worker.state == .unavailable)
            #expect(status.worker.leaseBytes == 0)

            // No model: a reindex is refused with the reason.
            #expect(await state.startReindex() == nil)
            #expect(state.lastError != nil)
            state.clearError()
            // Cancelling with nothing running is fine.
            #expect(await state.cancelReindex() != nil)

            // The two settings exist and switch the worker state.
            #expect(await state.updateSettings(["memory.embeddings_enabled": .bool(false)]))
            await state.refreshEmbeddings()
            #expect(state.embeddingsStatus?.enabled == false)
            #expect(state.embeddingsStatus?.worker.state == .disabled)
            #expect(await state.updateSettings([
                "memory.embeddings_enabled": .bool(true),
                "memory.embedding_model_id": .string("bge-m3"),
            ]))
            await state.refreshEmbeddings()
            #expect(state.embeddingsStatus?.modelID == "bge-m3")
            #expect(state.embeddingsStatus?.worker.state == .unavailable)
        }
    }
}
