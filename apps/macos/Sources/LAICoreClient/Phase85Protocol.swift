import Foundation

// Phase 8.5 messages — Swift mirror of the embeddings payloads in `lai-contracts`
// (`ipc_payloads.rs`, `components/embeddings.rs`; see schemas/ipc/v1).

public enum Phase85Requests {
    public enum MemoryEmbeddingsStatus: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = MemoryEmbeddingsStatusPayload
        public static let type = "memory.embeddings_status"; public static let responseType = "memory.embeddings_status_result"
    }
    public enum MemoryReindexEmbeddings: CoreRequest {
        public typealias Payload = MemoryReindexEmbeddingsPayload; public typealias Response = MemoryEmbeddingsStatusPayload
        public static let type = "memory.reindex_embeddings"; public static let responseType = "memory.embeddings_status_result"
    }

    public static let all: [any CoreRequest.Type] = [MemoryEmbeddingsStatus.self, MemoryReindexEmbeddings.self]
}

public enum ReindexAction: String, Codable, Sendable { case start, cancel }

public struct MemoryReindexEmbeddingsPayload: WirePayload {
    public var action: ReindexAction
    public var force: Bool
    public init(action: ReindexAction = .start, force: Bool = false) {
        self.action = action
        self.force = force
    }
    enum CodingKeys: String, CodingKey, CaseIterable { case action, force }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum EmbeddingWorkerState: String, Codable, Sendable {
    case disabled, unavailable, idle, loading, ready, evicted, failed
}

public enum ReindexJobStatus: String, Codable, Sendable {
    case running, paused, completed, cancelled, failed
}

public struct EmbeddingModelInfo: WirePayload, Identifiable {
    public var id: String
    public var path: String
    public var sizeBytes: Int
    public var architecture: String
    public var dimensions: Int
    public var contextLength: Int
    public var pooling: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, path, sizeBytes = "size_bytes", architecture, dimensions
        case contextLength = "context_length", pooling
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct EmbeddingWorkerStatus: WirePayload {
    public var state: EmbeddingWorkerState
    public var modelID: String?
    public var pid: Int?
    public var residentBytes: Int?
    public var leaseBytes: Int
    public var evictions: Int
    public var lastError: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case state, modelID = "model_id", pid, residentBytes = "resident_bytes"
        case leaseBytes = "lease_bytes", evictions, lastError = "last_error"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct EmbeddingReindexJob: WirePayload, Identifiable {
    public var id: UUID
    public var modelID: String
    public var status: ReindexJobStatus
    public var total: Int
    public var done: Int
    public var failed: Int
    public var force: Bool
    public var pauseReason: String?
    public var error: String?
    public var startedAt: Date
    public var updatedAt: Date
    public var finishedAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, modelID = "model_id", status, total, done, failed, force
        case pauseReason = "pause_reason", error, startedAt = "started_at", updatedAt = "updated_at"
        case finishedAt = "finished_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct EmbeddingsStatus: WirePayload {
    public var enabled: Bool
    public var modelID: String
    public var model: EmbeddingModelInfo?
    public var availableModels: [EmbeddingModelInfo]
    public var worker: EmbeddingWorkerStatus
    public var eligible: Int
    public var indexed: Int
    public var stale: Int
    public var job: EmbeddingReindexJob?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled, modelID = "model_id", model, availableModels = "available_models", worker
        case eligible, indexed, stale, job
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))

    /// The reindex job is running or waiting to continue.
    public var reindexing: Bool {
        guard let job else { return false }
        return job.status == .running || job.status == .paused
    }
}

public struct MemoryEmbeddingsStatusPayload: WirePayload {
    public var status: EmbeddingsStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
