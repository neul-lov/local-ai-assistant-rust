import Foundation

// Phase 2 messages — Swift mirror of `lai-contracts` `ipc_payloads.rs` (see schemas/ipc/v1).
// Every request is described by a `CoreRequest` type that names its wire type, payload and response.

// MARK: - Request descriptors

public protocol CoreRequest: Sendable {
    associatedtype Payload: WirePayload
    associatedtype Response: WirePayload
    static var type: String { get }
    static var responseType: String { get }
}

public enum CoreRequests {
    public enum ModelList: CoreRequest {
        public typealias Payload = ModelListPayload; public typealias Response = ModelListResultPayload
        public static let type = "model.list"; public static let responseType = "model.list_result"
    }
    public enum ModelEstimate: CoreRequest {
        public typealias Payload = ModelRefPayload; public typealias Response = ModelEstimateResultPayload
        public static let type = "model.estimate"; public static let responseType = "model.estimate_result"
    }
    public enum ModelLoad: CoreRequest {
        public typealias Payload = ModelRefPayload; public typealias Response = ModelStatusPayload
        public static let type = "model.load"; public static let responseType = "model.status"
    }
    public enum ModelUnload: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ModelStatusPayload
        public static let type = "model.unload"; public static let responseType = "model.status"
    }
    public enum ModelSwitch: CoreRequest {
        public typealias Payload = ModelRefPayload; public typealias Response = ModelStatusPayload
        public static let type = "model.switch"; public static let responseType = "model.status"
    }
    public enum ModelGetStatus: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ModelStatusPayload
        public static let type = "model.get_status"; public static let responseType = "model.status"
    }
    public enum ModelRegisterCustom: CoreRequest {
        public typealias Payload = ModelRegisterCustomPayload; public typealias Response = ModelRegisteredPayload
        public static let type = "model.register_custom"; public static let responseType = "model.registered"
    }
    public enum ModelUnregisterCustom: CoreRequest {
        public typealias Payload = ModelUnregisterCustomPayload; public typealias Response = RemovedPayload
        public static let type = "model.unregister_custom"; public static let responseType = "model.unregistered"
    }
    public enum ChatSend: CoreRequest {
        public typealias Payload = ChatSendPayload; public typealias Response = ChatReplyPayload
        public static let type = "chat.send"; public static let responseType = "chat.reply"
    }
    public enum ChatHistory: CoreRequest {
        public typealias Payload = ChatHistoryPayload; public typealias Response = ChatHistoryResultPayload
        public static let type = "chat.history"; public static let responseType = "chat.history_result"
    }
    public enum ChatSessions: CoreRequest {
        public typealias Payload = ChatSessionsPayload; public typealias Response = ChatSessionsResultPayload
        public static let type = "chat.sessions"; public static let responseType = "chat.sessions_result"
    }
    public enum ChatRenameSession: CoreRequest {
        public typealias Payload = ChatRenameSessionPayload; public typealias Response = ChatSessionPayload
        public static let type = "chat.rename_session"; public static let responseType = "chat.session"
    }
    public enum ChatNewSession: CoreRequest {
        public typealias Payload = ChatNewSessionPayload; public typealias Response = ChatSessionPayload
        public static let type = "chat.new_session"; public static let responseType = "chat.session"
    }
    public enum SettingsGet: CoreRequest {
        public typealias Payload = SettingsGetPayload; public typealias Response = SettingsValuesPayload
        public static let type = "settings.get"; public static let responseType = "settings.values"
    }
    public enum SettingsUpdate: CoreRequest {
        public typealias Payload = SettingsUpdatePayload; public typealias Response = SettingsValuesPayload
        public static let type = "settings.update"; public static let responseType = "settings.values"
    }
    public enum TasksList: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = TasksListResultPayload
        public static let type = "tasks.list"; public static let responseType = "tasks.list_result"
    }
    public enum TaskCancel: CoreRequest {
        public typealias Payload = TaskCancelPayload; public typealias Response = TaskCancelResultPayload
        public static let type = "tasks.cancel"; public static let responseType = "tasks.cancel_result"
    }
    public enum ApprovalsList: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ApprovalsListResultPayload
        public static let type = "approvals.list"; public static let responseType = "approvals.list_result"
    }
    public enum ApprovalDecide: CoreRequest {
        public typealias Payload = ApprovalDecidePayload; public typealias Response = ApprovalDecidedPayload
        public static let type = "approvals.decide"; public static let responseType = "approvals.decided"
    }
    public enum PermissionsList: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = PermissionsListResultPayload
        public static let type = "permissions.list"; public static let responseType = "permissions.list_result"
    }
    public enum PermissionRevoke: CoreRequest {
        public typealias Payload = PermissionRevokePayload; public typealias Response = RemovedPayload
        public static let type = "permissions.revoke"; public static let responseType = "permissions.revoked"
    }
    public enum ResourcesSnapshot: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ResourcesSnapshotPayload
        public static let type = "resources.snapshot"; public static let responseType = "resources.snapshot_result"
    }
    public enum DashboardSnapshot: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = DashboardSnapshotPayload
        public static let type = "dashboard.snapshot"; public static let responseType = "dashboard.snapshot_result"
    }
    public enum MemoryStatsGet: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = MemoryStatsPayload
        public static let type = "memory.stats"; public static let responseType = "memory.stats_result"
    }
    public enum MemoryClear: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = MemoryClearedPayload
        public static let type = "memory.clear"; public static let responseType = "memory.cleared"
    }
    public enum Power: CoreRequest {
        public typealias Payload = PowerPayload; public typealias Response = PowerAckPayload
        public static let type = "system.power"; public static let responseType = "system.power_ack"
    }

    /// Every Phase 2 request, used to validate envelopes by wire type.
    public static let all: [any CoreRequest.Type] = [
        ModelList.self, ModelEstimate.self, ModelLoad.self, ModelUnload.self, ModelSwitch.self,
        ModelGetStatus.self, ModelRegisterCustom.self, ModelUnregisterCustom.self, ChatSend.self,
        ChatHistory.self, ChatNewSession.self, ChatSessions.self, ChatRenameSession.self, SettingsGet.self, SettingsUpdate.self, TasksList.self,
        TaskCancel.self, ApprovalsList.self, ApprovalDecide.self, PermissionsList.self,
        PermissionRevoke.self, ResourcesSnapshot.self, DashboardSnapshot.self, MemoryStatsGet.self,
        MemoryClear.self, Power.self,
    ] + Phase3Requests.all + Phase4Requests.all + Phase5Requests.all + Phase6Requests.all + Phase7Requests.all + Phase85Requests.all + ToolsRequests.all + LoginsRequests.all + RoutingRequests.all
}

/// Server events. `chat.delta` belongs to its request and comes before its response. Agent events
/// (`agent.step`, `agent.task`) are broadcast to every connected client for as long as the task
/// runs — after `agent.started` — carrying the request_id of the request that started the task.
public enum CoreEvents {
    public static let chatDelta = "chat.delta"
    public static let agentStep = "agent.step"
    public static let agentTask = "agent.task"
    /// Pushed to connections that sent `ui.subscribe`, carrying that request's id.
    public static let uiNotification = "ui.notification"
    public static let all: Set<String> = [chatDelta, agentStep, agentTask, uiNotification]
}

extension CoreRequest {
    static func validateRequestPayload(_ data: Data) throws {
        _ = try WireJSON.decoder().decode(Strict<Payload>.self, from: data)
    }

    static func validateResponsePayload(_ data: Data) throws {
        _ = try WireJSON.decoder().decode(Strict<Response>.self, from: data)
    }
}

enum WireRegistry {
    static let requests: [String: any CoreRequest.Type] = Dictionary(
        uniqueKeysWithValues: CoreRequests.all.map { ($0.type, $0) }
    )
    static let responses: [String: any CoreRequest.Type] = Dictionary(
        CoreRequests.all.map { ($0.responseType, $0) }, uniquingKeysWith: { first, _ in first }
    )

    static func validateEvent(type: String, payload: Data) throws {
        switch type {
        case CoreEvents.chatDelta: _ = try WireJSON.decoder().decode(Strict<ChatDeltaPayload>.self, from: payload)
        case CoreEvents.agentStep: _ = try WireJSON.decoder().decode(Strict<AgentStepEventPayload>.self, from: payload)
        case CoreEvents.agentTask: _ = try WireJSON.decoder().decode(Strict<AgentResultPayload>.self, from: payload)
        case CoreEvents.uiNotification:
            _ = try WireJSON.decoder().decode(Strict<UINotificationPayload>.self, from: payload)
        default: throw CoreClientError.unknownMessageType(type)
        }
    }
}

extension JSONValue {
    /// Encodes a payload into a JSON value (keeps the wire field names).
    public init<T: Encodable>(encoding value: T) throws {
        let data = try WireJSON.encoder().encode(value)
        self = try WireJSON.decoder().decode(JSONValue.self, from: data)
    }

    public func data() throws -> Data { try WireJSON.encoder().encode(self) }

    public func decode<T: Decodable>(_ type: T.Type) throws -> T {
        try WireJSON.decoder().decode(T.self, from: try data())
    }

    public var stringValue: String? { if case .string(let s) = self { s } else { nil } }
    public var boolValue: Bool? { if case .bool(let b) = self { b } else { nil } }
    public var doubleValue: Double? { if case .number(let n) = self { n } else { nil } }
    public var intValue: Int? {
        if case .number(let n) = self, n.rounded() == n, abs(n) < 9.0e15 { Int(n) } else { nil }
    }
}

// MARK: - Models

public enum ModelEngine: String, Codable, Sendable, CaseIterable { case mlx, llamaCpp = "llama_cpp" }
public enum ModelFormat: String, Codable, Sendable { case mlx, gguf }
public enum ModelFamily: String, Codable, Sendable {
    case qwen35_9b = "qwen3.5-9b", gemma4_12b = "gemma-4-12b", other
}
public enum ModelSource: String, Codable, Sendable { case managed, searchPath = "search_path", custom, catalog }
public enum ModelState: String, Codable, Sendable {
    case unloaded, loading, ready, generating, unloading, crashed, failed
}

public struct ModelArchitecture: WirePayload {
    public var architecture: String
    public var layers: Int
    public var kvLayers: Int
    public var kvHeads: Int
    public var keyDim: Int
    public var valueDim: Int
    public var hiddenSize: Int
    public var vocabSize: Int
    public var nativeContextLength: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case architecture, layers, kvLayers = "kv_layers", kvHeads = "kv_heads", keyDim = "key_dim"
        case valueDim = "value_dim", hiddenSize = "hidden_size", vocabSize = "vocab_size"
        case nativeContextLength = "native_context_length"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelDescriptor: WirePayload, Identifiable, Hashable {
    public var id: String
    public var displayName: String
    public var family: ModelFamily
    public var engine: ModelEngine
    public var format: ModelFormat
    public var source: ModelSource
    public var available: Bool
    public var path: String?
    public var sizeBytes: Int
    public var quantization: String?
    public var architecture: ModelArchitecture?
    public var note: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, displayName = "display_name", family, engine, format, source, available, path
        case sizeBytes = "size_bytes", quantization, architecture, note
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static func == (a: Self, b: Self) -> Bool { a.id == b.id && a.available == b.available && a.path == b.path }
    public func hash(into h: inout Hasher) { h.combine(id) }
}

public struct InferenceParams: WirePayload {
    public var temperature: Double
    public var topP: Double
    public var topK: Int
    public var contextLength: Int
    public var maxTokens: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case temperature, topP = "top_p", topK = "top_k", contextLength = "context_length", maxTokens = "max_tokens"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(temperature: Double, topP: Double, topK: Int, contextLength: Int, maxTokens: Int) {
        self.temperature = temperature
        self.topP = topP
        self.topK = topK
        self.contextLength = contextLength
        self.maxTokens = maxTokens
    }
}

public struct SamplingOverrides: WirePayload {
    public var temperature: Double?
    public var topP: Double?
    public var topK: Int?
    public var maxTokens: Int?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case temperature, topP = "top_p", topK = "top_k", maxTokens = "max_tokens"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(temperature: Double? = nil, topP: Double? = nil, topK: Int? = nil, maxTokens: Int? = nil) {
        self.temperature = temperature
        self.topP = topP
        self.topK = topK
        self.maxTokens = maxTokens
    }
}

public struct MemoryEstimate: WirePayload {
    public var weightsBytes: Int
    public var kvCacheBytes: Int
    public var overheadBytes: Int
    public var inferenceBytes: Int
    public var parallelGenerations: Int
    public var totalBytes: Int
    public var budgetBytes: Int
    public var fits: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case weightsBytes = "weights_bytes", kvCacheBytes = "kv_cache_bytes", overheadBytes = "overhead_bytes"
        case inferenceBytes = "inference_bytes", parallelGenerations = "parallel_generations"
        case totalBytes = "total_bytes", budgetBytes = "budget_bytes", fits
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelStatus: WirePayload {
    public var state: ModelState
    public var model: ModelDescriptor?
    public var params: InferenceParams?
    public var estimate: MemoryEstimate?
    public var measuredBytes: Int?
    public var peakMeasuredBytes: Int?
    public var workerPID: Int?
    public var activeGenerations: Int
    public var queuedGenerations: Int
    public var loadedAt: Date?
    public var lastError: String?
    public var crashCount: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case state, model, params, estimate, measuredBytes = "measured_bytes"
        case peakMeasuredBytes = "peak_measured_bytes", workerPID = "worker_pid"
        case activeGenerations = "active_generations", queuedGenerations = "queued_generations"
        case loadedAt = "loaded_at", lastError = "last_error", crashCount = "crash_count"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum ResourceKind: String, Codable, Sendable {
    case modelWeights = "model_weights", kvCache = "kv_cache", engineOverhead = "engine_overhead", inference
    case other
    public init(from decoder: Decoder) throws {
        self = ResourceKind(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .other
    }
}

public struct ResourceLease: WirePayload, Identifiable {
    public var id: UUID
    public var owner: String
    public var kind: ResourceKind
    public var memoryBytes: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case id, owner, kind, memoryBytes = "memory_bytes" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ResourceSnapshot: WirePayload {
    public var budgetBytes: Int
    public var hardCapBytes: Int
    public var reservedBytes: Int
    public var measuredModelBytes: Int?
    public var systemTotalBytes: Int
    public var systemAvailableBytes: Int
    public var leases: [ResourceLease]
    /// Phase 8 Resource Governor (absent from an older core).
    public var governor: GovernorState?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case budgetBytes = "budget_bytes", hardCapBytes = "hard_cap_bytes", reservedBytes = "reserved_bytes"
        case measuredModelBytes = "measured_model_bytes", systemTotalBytes = "system_total_bytes"
        case systemAvailableBytes = "system_available_bytes", leases, governor
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Phase 8: Resource Governor

public enum PressureLevel: String, Codable, Sendable, CaseIterable, Comparable {
    case nominal, reduced, constrained, critical
    private var rank: Int { Self.allCases.firstIndex(of: self)! }
    public static func < (a: Self, b: Self) -> Bool { a.rank < b.rank }
}
public enum MemoryPressureLevel: String, Codable, Sendable { case normal, warning, critical }
public enum ThermalLevel: String, Codable, Sendable { case nominal, fair, serious, critical }
public enum PowerSourceKind: String, Codable, Sendable { case ac, battery, unknown }

/// One reading of the system's state (the helper's `system.pressure`).
public struct PressureSignals: WirePayload {
    public var memoryPressure: MemoryPressureLevel
    public var memoryTotalBytes: Int
    public var memoryAvailableBytes: Int
    public var cpuLoad: Double
    public var thermalState: ThermalLevel
    public var powerSource: PowerSourceKind
    public var batteryPercent: Int?
    public var lowPowerMode: Bool
    /// GPU busy fraction (0...1) of the whole device / of other apps; nil = not available.
    public var gpuUtilization: Double?
    public var gpuOtherUtilization: Double?
    public var gpuMemoryInUseBytes: Int?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case memoryPressure = "memory_pressure", memoryTotalBytes = "memory_total_bytes"
        case memoryAvailableBytes = "memory_available_bytes", cpuLoad = "cpu_load"
        case thermalState = "thermal_state", powerSource = "power_source"
        case batteryPercent = "battery_percent", lowPowerMode = "low_power_mode"
        case gpuUtilization = "gpu_utilization", gpuOtherUtilization = "gpu_other_utilization"
        case gpuMemoryInUseBytes = "gpu_memory_in_use_bytes"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// What a level allows (the core's `POLICY_TABLE` row).
public struct GovernorPolicy: WirePayload {
    public var level: PressureLevel
    public var inferenceDelayMs: Int
    /// Pause between generation steps (the engine is suspended meanwhile).
    public var tokenPauseMs: Int
    public var maxResponseFraction: Double
    public var contextBudgetFraction: Double
    public var backgroundConsolidation: Bool
    public var schedulerMaxConcurrent: Int
    public var screenIntervalMultiplier: Int
    public var browserMaxSessions: Int
    public var browserMemoryFraction: Double
    enum CodingKeys: String, CodingKey, CaseIterable {
        case level, inferenceDelayMs = "inference_delay_ms", maxResponseFraction = "max_response_fraction"
        case tokenPauseMs = "token_pause_ms"
        case contextBudgetFraction = "context_budget_fraction", backgroundConsolidation = "background_consolidation"
        case schedulerMaxConcurrent = "scheduler_max_concurrent", screenIntervalMultiplier = "screen_interval_multiplier"
        case browserMaxSessions = "browser_max_sessions", browserMemoryFraction = "browser_memory_fraction"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct GovernorTransition: WirePayload {
    public var from: PressureLevel
    public var to: PressureLevel
    public var at: Date
    public var reasons: [String]
    enum CodingKeys: String, CodingKey, CaseIterable { case from, to, at, reasons }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct GovernorPending: WirePayload {
    public var toward: PressureLevel
    public var samples: Int
    public var needed: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case toward, samples, needed }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// The governor as `resources.snapshot` reports it.
public struct GovernorState: WirePayload {
    public var enabled: Bool
    public var level: PressureLevel
    public var since: Date
    public var lastTransition: GovernorTransition?
    public var sampledLevel: PressureLevel?
    public var reasons: [String]
    public var signals: PressureSignals?
    public var sampledAt: Date?
    public var pending: GovernorPending?
    public var source: String
    public var sampleIntervalMs: Int
    public var samples: Int
    public var failedSamples: Int
    public var lastError: String?
    public var helperPID: Int?
    public var policy: GovernorPolicy
    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled, level, since, lastTransition = "last_transition", sampledLevel = "sampled_level"
        case reasons, signals, sampledAt = "sampled_at", pending, source
        case sampleIntervalMs = "sample_interval_ms", samples, failedSamples = "failed_samples"
        case lastError = "last_error", helperPID = "helper_pid", policy
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum TaskKind: String, Codable, Sendable {
    case modelLoad = "model_load", modelUnload = "model_unload", modelSwitch = "model_switch"
    case generation, approvalWait = "approval_wait", agentTask = "agent_task", consolidation
    case scheduledTask = "scheduled_task"
}
public enum TaskState: String, Codable, Sendable { case queued, running, cancelling }

public struct TaskInfo: WirePayload, Identifiable {
    public var id: UUID
    public var kind: TaskKind
    public var title: String
    public var state: TaskState
    public var startedAt: Date
    public var requestID: UUID?
    public var clientName: String?
    public var cancellable: Bool
    public var detail: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, kind, title, state, startedAt = "started_at", requestID = "request_id"
        case clientName = "client_name", cancellable, detail
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum GrantScope: String, Codable, Sendable, CaseIterable { case once, session, persistent }

public struct PendingApproval: WirePayload, Identifiable {
    public var id: UUID
    public var capability: String
    public var requester: String
    public var purpose: String
    public var resource: String?
    public var requestID: UUID?
    public var createdAt: Date
    public var expiresAt: Date
    /// The agent task asking, its goal (the user's words) and what exactly would run.
    public var taskID: UUID?
    public var goal: String?
    public var preview: String?
    /// Cannot be undone: allowed only once, and only with an explicit confirmation.
    public var confirm: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, capability, requester, purpose, resource, requestID = "request_id"
        case createdAt = "created_at", expiresAt = "expires_at", taskID = "task_id", goal, preview, confirm
    }
    public init(id: UUID, capability: String, requester: String, purpose: String, resource: String? = nil,
                requestID: UUID? = nil, createdAt: Date, expiresAt: Date, taskID: UUID? = nil, goal: String? = nil,
                preview: String? = nil, confirm: Bool = false) {
        self.id = id; self.capability = capability; self.requester = requester; self.purpose = purpose
        self.resource = resource; self.requestID = requestID; self.createdAt = createdAt; self.expiresAt = expiresAt
        self.taskID = taskID; self.goal = goal; self.preview = preview; self.confirm = confirm
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct PermissionGrant: WirePayload, Identifiable {
    public var id: UUID
    public var capability: String
    public var scope: GrantScope
    public var resource: String?
    public var requester: String
    public var grantedAt: Date
    public var expiresAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, capability, scope, resource, requester, grantedAt = "granted_at", expiresAt = "expires_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum ChatRole: String, Codable, Sendable { case system, user, assistant }

public struct ChatRecord: WirePayload, Identifiable {
    public var id: Int
    public var sessionID: UUID
    public var role: ChatRole
    public var content: String
    public var createdAt: Date
    /// Tokens measured with the model's tokenizer (0 until measured).
    public var tokenCount: Int?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, sessionID = "session_id", role, content, createdAt = "created_at", tokenCount = "token_count"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatSessionInfo: WirePayload, Identifiable {
    public var id: UUID
    public var title: String?
    public var createdAt: Date
    public var updatedAt: Date
    public var messageCount: Int
    /// Never sent to a cloud model: marked by the user, or something private came into it. One way.
    public var localOnly: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, title, createdAt = "created_at", updatedAt = "updated_at", messageCount = "message_count"
        case localOnly = "local_only"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryStats: WirePayload {
    public var sessions: Int
    public var messages: Int
    public var databaseBytes: Int
    public var oldestMessageAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessions, messages, databaseBytes = "database_bytes", oldestMessageAt = "oldest_message_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SettingDescription: WirePayload, Identifiable {
    public var key: String
    public var description: String
    public var `default`: JSONValue
    public var id: String { key }
    enum CodingKeys: String, CodingKey, CaseIterable { case key, description, `default` }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Payloads

public struct ModelListPayload: WirePayload {
    public var refresh: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case refresh }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(refresh: Bool = true) { self.refresh = refresh }
}

public struct ModelListResultPayload: WirePayload {
    public var models: [ModelDescriptor]
    public var status: ModelStatus
    public var budgetBytes: Int
    public var hardCapBytes: Int
    public var modelsDir: String
    enum CodingKeys: String, CodingKey, CaseIterable {
        case models, status, budgetBytes = "budget_bytes", hardCapBytes = "hard_cap_bytes", modelsDir = "models_dir"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelRefPayload: WirePayload {
    public var modelID: String
    public var params: InferenceParams?
    enum CodingKeys: String, CodingKey, CaseIterable { case modelID = "model_id", params }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(modelID: String, params: InferenceParams? = nil) {
        self.modelID = modelID
        self.params = params
    }
}

public struct ModelEstimateResultPayload: WirePayload {
    public var modelID: String
    public var params: InferenceParams
    public var estimate: MemoryEstimate
    enum CodingKeys: String, CodingKey, CaseIterable { case modelID = "model_id", params, estimate }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelStatusPayload: WirePayload {
    public var status: ModelStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelRegisterCustomPayload: WirePayload {
    public var path: String
    enum CodingKeys: String, CodingKey, CaseIterable { case path }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(path: String) { self.path = path }
}

public struct ModelRegisteredPayload: WirePayload {
    public var model: ModelDescriptor
    enum CodingKeys: String, CodingKey, CaseIterable { case model }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ModelUnregisterCustomPayload: WirePayload {
    public var modelID: String
    enum CodingKeys: String, CodingKey, CaseIterable { case modelID = "model_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(modelID: String) { self.modelID = modelID }
}

public struct RemovedPayload: WirePayload {
    public var removed: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case removed }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatSendPayload: WirePayload {
    public var sessionID: UUID?
    public var text: String
    public var overrides: SamplingOverrides?
    /// nil: the `chat.tools_enabled` setting decides; false: never use tools for this message.
    public var useTools: Bool?
    /// true: this message, and from now on its conversation, stays on this Mac.
    public var localOnly: Bool?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessionID = "session_id", text, overrides, useTools = "use_tools", localOnly = "local_only"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(sessionID: UUID? = nil, text: String, overrides: SamplingOverrides? = nil, useTools: Bool? = nil, localOnly: Bool? = nil) {
        self.sessionID = sessionID
        self.text = text
        self.overrides = overrides
        self.useTools = useTools
        self.localOnly = localOnly
    }
}

public struct ChatDeltaPayload: WirePayload {
    public var sessionID: UUID
    public var index: Int
    public var text: String
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id", index, text }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum FinishReason: String, Codable, Sendable { case stop, length, cancelled }

public struct ChatReplyPayload: WirePayload {
    public var sessionID: UUID
    public var messageID: Int?
    public var text: String
    public var finishReason: FinishReason
    public var promptTokens: Int
    public var completionTokens: Int
    public var modelID: String
    public var durationMs: Double
    /// The agent task that ran tools for this reply.
    public var toolTaskID: UUID?
    /// The model that answered (nil: the app knew the reply itself).
    public var route: RouteTaken?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessionID = "session_id", messageID = "message_id", text, finishReason = "finish_reason"
        case promptTokens = "prompt_tokens", completionTokens = "completion_tokens", modelID = "model_id"
        case durationMs = "duration_ms", toolTaskID = "tool_task_id", route
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatHistoryPayload: WirePayload {
    public var sessionID: UUID?
    public var limit: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id", limit }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(sessionID: UUID? = nil, limit: Int = 100) {
        self.sessionID = sessionID
        self.limit = limit
    }
}

public struct ChatHistoryResultPayload: WirePayload {
    public var session: ChatSessionInfo?
    public var messages: [ChatRecord]
    enum CodingKeys: String, CodingKey, CaseIterable { case session, messages }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatSessionsPayload: WirePayload {
    public var limit: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case limit }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(limit: Int = 50) { self.limit = limit }
}

public struct ChatSessionsResultPayload: WirePayload {
    public var sessions: [ChatSessionInfo]
    enum CodingKeys: String, CodingKey, CaseIterable { case sessions }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatRenameSessionPayload: WirePayload {
    public var sessionID: UUID
    public var title: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id", title }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(sessionID: UUID, title: String?) { self.sessionID = sessionID; self.title = title }
}

public struct ChatNewSessionPayload: WirePayload {
    public var title: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case title }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(title: String? = nil) { self.title = title }
}

public struct ChatSessionPayload: WirePayload {
    public var session: ChatSessionInfo
    enum CodingKeys: String, CodingKey, CaseIterable { case session }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SettingsGetPayload: WirePayload {
    public var keys: [String]?
    enum CodingKeys: String, CodingKey, CaseIterable { case keys }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(keys: [String]? = nil) { self.keys = keys }
}

public struct SettingsValuesPayload: WirePayload {
    public var values: [String: JSONValue]
    public var definitions: [SettingDescription]
    enum CodingKeys: String, CodingKey, CaseIterable { case values, definitions }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SettingsUpdatePayload: WirePayload {
    public var values: [String: JSONValue]
    enum CodingKeys: String, CodingKey, CaseIterable { case values }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(values: [String: JSONValue]) { self.values = values }
}

public struct TasksListResultPayload: WirePayload {
    public var tasks: [TaskInfo]
    enum CodingKeys: String, CodingKey, CaseIterable { case tasks }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct TaskCancelPayload: WirePayload {
    public var taskID: UUID
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(taskID: UUID) { self.taskID = taskID }
}

public struct TaskCancelResultPayload: WirePayload {
    public var taskID: UUID
    public var cancelled: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id", cancelled }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ApprovalsListResultPayload: WirePayload {
    public var approvals: [PendingApproval]
    enum CodingKeys: String, CodingKey, CaseIterable { case approvals }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ApprovalDecidePayload: WirePayload {
    public var approvalID: UUID
    public var allow: Bool
    public var scope: GrantScope
    /// Required (true) to allow an approval marked `confirm`.
    public var confirm: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case approvalID = "approval_id", allow, scope, confirm }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(approvalID: UUID, allow: Bool, scope: GrantScope = .once, confirm: Bool = false) {
        self.approvalID = approvalID
        self.allow = allow
        self.scope = scope
        self.confirm = confirm
    }
}

public struct ApprovalDecidedPayload: WirePayload {
    public var approvalID: UUID
    public var allow: Bool
    public var scope: GrantScope
    enum CodingKeys: String, CodingKey, CaseIterable { case approvalID = "approval_id", allow, scope }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct PermissionsListResultPayload: WirePayload {
    public var grants: [PermissionGrant]
    enum CodingKeys: String, CodingKey, CaseIterable { case grants }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct PermissionRevokePayload: WirePayload {
    public var grantID: UUID
    enum CodingKeys: String, CodingKey, CaseIterable { case grantID = "grant_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(grantID: UUID) { self.grantID = grantID }
}

public struct ResourcesSnapshotPayload: WirePayload {
    public var snapshot: ResourceSnapshot
    enum CodingKeys: String, CodingKey, CaseIterable { case snapshot }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct DashboardSnapshotPayload: WirePayload {
    public var model: ModelStatus
    public var resources: ResourceSnapshot
    public var tasks: [TaskInfo]
    public var approvals: [PendingApproval]
    public var health: OverallHealth
    public var suspended: Bool
    public var generatedAt: Date
    public var routing: RoutingStatus?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case model, resources, tasks, approvals, health, suspended, generatedAt = "generated_at", routing
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryStatsPayload: WirePayload {
    public var stats: MemoryStats
    enum CodingKeys: String, CodingKey, CaseIterable { case stats }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryClearedPayload: WirePayload {
    public var sessionsDeleted: Int
    public var messagesDeleted: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessionsDeleted = "sessions_deleted", messagesDeleted = "messages_deleted"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum PowerEvent: String, Codable, Sendable { case sleep, wake }

public struct PowerPayload: WirePayload {
    public var event: PowerEvent
    enum CodingKeys: String, CodingKey, CaseIterable { case event }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(event: PowerEvent) { self.event = event }
}

public struct PowerAckPayload: WirePayload {
    public var event: PowerEvent
    public var suspended: Bool
    public var cancelledGenerations: Int
    public var modelState: String
    enum CodingKeys: String, CodingKey, CaseIterable {
        case event, suspended, cancelledGenerations = "cancelled_generations", modelState = "model_state"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
