import Foundation
import LAICoreClient

extension AppState {
    // MARK: Embeddings and hybrid recall (`memory.embeddings_status`, `memory.reindex_embeddings`)

    public func refreshEmbeddings() async {
        do {
            embeddingsStatus = try await connection.call(Phase85Requests.MemoryEmbeddingsStatus.self).status
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Start the batch reindex (`force`: re-embed every memory, not only missing or outdated ones).
    @discardableResult
    public func startReindex(force: Bool = false) async -> EmbeddingsStatus? {
        await reindex(MemoryReindexEmbeddingsPayload(action: .start, force: force))
    }

    @discardableResult
    public func cancelReindex() async -> EmbeddingsStatus? {
        await reindex(MemoryReindexEmbeddingsPayload(action: .cancel))
    }

    private func reindex(_ payload: MemoryReindexEmbeddingsPayload) async -> EmbeddingsStatus? {
        let result = await run { [connection] in
            try await connection.call(Phase85Requests.MemoryReindexEmbeddings.self, payload)
        }
        if let status = result?.status { embeddingsStatus = status }
        return result?.status
    }
}
