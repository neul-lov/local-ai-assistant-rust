import Foundation

// Phase 3 messages — Swift mirror of the agent, long-term memory and context payloads in
// `lai-contracts` `ipc_payloads.rs` (see schemas/ipc/v1).

public enum Phase3Requests {
    /// Answers at once with `agent.started`; progress follows as broadcast `agent.step` / `agent.task` events.
    public enum AgentRun: CoreRequest {
        public typealias Payload = AgentRunPayload; public typealias Response = AgentResultPayload
        public static let type = "agent.run"; public static let responseType = "agent.started"
    }
    public enum AgentResume: CoreRequest {
        public typealias Payload = AgentTaskRefPayload; public typealias Response = AgentResultPayload
        public static let type = "agent.resume"; public static let responseType = "agent.started"
    }
    public enum AgentCancel: CoreRequest {
        public typealias Payload = AgentTaskRefPayload; public typealias Response = AgentResultPayload
        public static let type = "agent.cancel"; public static let responseType = "agent.result"
    }
    public enum AgentList: CoreRequest {
        public typealias Payload = AgentListPayload; public typealias Response = AgentListResultPayload
        public static let type = "agent.list"; public static let responseType = "agent.list_result"
    }
    public enum AgentGet: CoreRequest {
        public typealias Payload = AgentTaskRefPayload; public typealias Response = AgentDetailPayload
        public static let type = "agent.get"; public static let responseType = "agent.detail"
    }
    public enum MemoryRemember: CoreRequest {
        public typealias Payload = MemoryRememberPayload; public typealias Response = MemoryWriteResultPayload
        public static let type = "memory.remember"; public static let responseType = "memory.write_result"
    }
    public enum MemorySearch: CoreRequest {
        public typealias Payload = MemorySearchPayload; public typealias Response = MemorySearchResultPayload
        public static let type = "memory.search"; public static let responseType = "memory.search_result"
    }
    public enum MemoryGet: CoreRequest {
        public typealias Payload = MemoryRefPayload; public typealias Response = MemoryDetailPayload
        public static let type = "memory.get"; public static let responseType = "memory.detail"
    }
    public enum MemoryUpdate: CoreRequest {
        public typealias Payload = MemoryUpdatePayload; public typealias Response = MemoryWriteResultPayload
        public static let type = "memory.update"; public static let responseType = "memory.write_result"
    }
    public enum MemoryVerify: CoreRequest {
        public typealias Payload = MemoryRefPayload; public typealias Response = MemoryWriteResultPayload
        public static let type = "memory.verify"; public static let responseType = "memory.write_result"
    }
    public enum MemoryRetract: CoreRequest {
        public typealias Payload = MemoryRetractPayload; public typealias Response = MemoryWriteResultPayload
        public static let type = "memory.retract"; public static let responseType = "memory.write_result"
    }
    public enum MemoryDelete: CoreRequest {
        public typealias Payload = MemoryDeletePayload; public typealias Response = MemoryErasedPayload
        public static let type = "memory.delete"; public static let responseType = "memory.erased"
    }
    public enum MemoryExport: CoreRequest {
        public typealias Payload = MemoryExportPayload; public typealias Response = MemoryExportedPayload
        public static let type = "memory.export"; public static let responseType = "memory.exported"
    }
    public enum ContextStatusGet: CoreRequest {
        public typealias Payload = ContextRefPayload; public typealias Response = ContextStatusResultPayload
        public static let type = "context.status"; public static let responseType = "context.status_result"
    }
    public enum ContextConsolidate: CoreRequest {
        public typealias Payload = ContextRefPayload; public typealias Response = ContextConsolidatedPayload
        public static let type = "context.consolidate"; public static let responseType = "context.consolidated"
    }

    public static let all: [any CoreRequest.Type] = [
        AgentRun.self, AgentResume.self, AgentCancel.self, AgentList.self, AgentGet.self,
        MemoryRemember.self, MemorySearch.self, MemoryGet.self, MemoryUpdate.self, MemoryVerify.self,
        MemoryRetract.self, MemoryDelete.self, MemoryExport.self, ContextStatusGet.self, ContextConsolidate.self,
    ]
}

// MARK: - Agent

public enum AgentTaskStatus: String, Codable, Sendable, CaseIterable {
    case queued, running, waitingApproval = "waiting_approval", interrupted, cancelled, succeeded, failed
}
public enum AgentPhase: String, Codable, Sendable { case plan, execute, observe, evaluate }
public enum StepStatus: String, Codable, Sendable {
    case started, completed, failed, unknownOutcome = "unknown_outcome"
}

public struct AgentTaskRecord: WirePayload, Identifiable {
    public var id: UUID
    public var sessionID: UUID?
    public var goal: String
    public var status: AgentTaskStatus
    public var allowedTools: [String]
    public var maxSteps: Int
    public var stepCount: Int
    public var toolCalls: Int
    public var tainted: Bool
    public var answer: String?
    public var errorCode: String?
    public var error: String?
    public var requestedBy: String
    public var resumeCount: Int
    public var createdAt: Date
    public var updatedAt: Date
    public var finishedAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, sessionID = "session_id", goal, status, allowedTools = "allowed_tools", maxSteps = "max_steps"
        case stepCount = "step_count", toolCalls = "tool_calls", tainted, answer, errorCode = "error_code", error
        case requestedBy = "requested_by", resumeCount = "resume_count", createdAt = "created_at"
        case updatedAt = "updated_at", finishedAt = "finished_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentStepRecord: WirePayload {
    public var taskID: UUID
    public var seq: Int
    public var phase: AgentPhase
    public var status: StepStatus
    public var tool: String?
    public var arguments: JSONValue?
    public var output: JSONValue?
    public var errorCode: String?
    public var startedAt: Date
    public var finishedAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case taskID = "task_id", seq, phase, status, tool, arguments, output, errorCode = "error_code"
        case startedAt = "started_at", finishedAt = "finished_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ToolInfo: WirePayload, Identifiable {
    public var name: String
    public var description: String
    public var sideEffect: Bool
    public var irreversible: Bool
    public var timeoutSeconds: Double
    public var argumentsSchema: [String: JSONValue]
    public var id: String { name }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case name, description, sideEffect = "side_effect", irreversible, timeoutSeconds = "timeout_seconds"
        case argumentsSchema = "arguments_schema"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentTaskDetail: WirePayload {
    public var task: AgentTaskRecord
    public var steps: [AgentStepRecord]
    enum CodingKeys: String, CodingKey, CaseIterable { case task, steps }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentRunPayload: WirePayload {
    public var goal: String
    public var sessionID: UUID?
    public var allowedTools: [String]?
    public var maxSteps: Int?
    /// Keep the task on this Mac.
    public var localOnly: Bool?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case goal, sessionID = "session_id", allowedTools = "allowed_tools", maxSteps = "max_steps", localOnly = "local_only"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(goal: String, sessionID: UUID? = nil, allowedTools: [String]? = nil, maxSteps: Int? = nil) {
        self.goal = goal; self.sessionID = sessionID; self.allowedTools = allowedTools; self.maxSteps = maxSteps
    }
}

public struct AgentTaskRefPayload: WirePayload {
    public var taskID: UUID
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(taskID: UUID) { self.taskID = taskID }
}

public struct AgentListPayload: WirePayload {
    public var statuses: [AgentTaskStatus]?
    public var limit: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case statuses, limit }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(statuses: [AgentTaskStatus]? = nil, limit: Int = 50) { self.statuses = statuses; self.limit = limit }
}

/// What one step did, as the core recorded it. Fields that do not apply to the phase are nil.
public struct AgentStepDetail: WirePayload {
    public var thought: String?
    public var action: String?
    public var tool: String?
    public var arguments: [String: JSONValue]?
    public var errorCode: String?
    public var error: String?
    public var eventID: Int?
    public var untrusted: Bool?
    public var continues: Bool?
    public var reason: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case thought, action, tool, arguments, errorCode = "error_code", error, eventID = "event_id", untrusted
        case continues, reason
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(thought: String? = nil, action: String? = nil, tool: String? = nil,
                arguments: [String: JSONValue]? = nil, errorCode: String? = nil, error: String? = nil,
                eventID: Int? = nil, untrusted: Bool? = nil, continues: Bool? = nil, reason: String? = nil) {
        self.thought = thought; self.action = action; self.tool = tool; self.arguments = arguments
        self.errorCode = errorCode; self.error = error; self.eventID = eventID; self.untrusted = untrusted
        self.continues = continues; self.reason = reason
    }
}

public struct AgentStepEventPayload: WirePayload {
    public var taskID: UUID
    public var seq: Int
    public var phase: AgentPhase
    public var status: StepStatus
    public var detail: AgentStepDetail
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id", seq, phase, status, detail }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentResultPayload: WirePayload {
    public var task: AgentTaskRecord
    enum CodingKeys: String, CodingKey, CaseIterable { case task }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentListResultPayload: WirePayload {
    public var tasks: [AgentTaskRecord]
    public var tools: [ToolInfo]
    enum CodingKeys: String, CodingKey, CaseIterable { case tasks, tools }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AgentDetailPayload: WirePayload {
    public var detail: AgentTaskDetail
    enum CodingKeys: String, CodingKey, CaseIterable { case detail }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Long-term memory

public enum MemoryKind: String, Codable, Sendable, CaseIterable { case semantic, episodic, procedural, relational, working }
public enum MemoryStatus: String, Codable, Sendable, CaseIterable { case candidate, active, disputed, superseded, retracted }
public enum Verification: String, Codable, Sendable {
    case userStated = "user_stated", userConfirmed = "user_confirmed", toolObserved = "tool_observed"
    case modelInferred = "model_inferred", untrustedSource = "untrusted_source"
}
public enum Sensitivity: String, Codable, Sendable { case normal, personal, sensitive }
public enum Trust: String, Codable, Sendable { case user, system, model, tool, untrusted }
public enum LinkRelation: String, Codable, Sendable {
    case relatedTo = "related_to", supports, contradicts, derivedFrom = "derived_from", about
    case partOf = "part_of", supersedes
}
public enum WriteOutcome: String, Codable, Sendable { case created, merged, updated, conflict, rejected }
public enum RetrievalMethod: String, Codable, Sendable { case fts, vector, hybrid }
public enum ErasureTarget: String, Codable, Sendable { case memory, session, event, task, all, retention }

public struct SourceRef: WirePayload {
    public var archiveEventID: Int?
    public var memoryUID: UUID?
    public var excerpt: String
    enum CodingKeys: String, CodingKey, CaseIterable {
        case archiveEventID = "archive_event_id", memoryUID = "memory_uid", excerpt
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(archiveEventID: Int? = nil, memoryUID: UUID? = nil, excerpt: String = "") {
        self.archiveEventID = archiveEventID; self.memoryUID = memoryUID; self.excerpt = excerpt
    }
}

public struct LinkRef: WirePayload {
    public var memoryUID: UUID
    public var relation: LinkRelation
    enum CodingKeys: String, CodingKey, CaseIterable { case memoryUID = "memory_uid", relation }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryProposal: WirePayload {
    public var kind: MemoryKind
    public var subject: String
    public var predicate: String?
    public var object: String?
    public var content: String
    public var tags: [String]
    public var confidence: Double
    public var importance: Double
    public var sources: [SourceRef]
    public var validUntil: Date?
    public var sessionID: UUID?
    public var taskID: UUID?
    public var links: [LinkRef]
    enum CodingKeys: String, CodingKey, CaseIterable {
        case kind, subject, predicate, object, content, tags, confidence, importance, sources
        case validUntil = "valid_until", sessionID = "session_id", taskID = "task_id", links
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    /// A fact the user states directly (no sources needed: the core archives the statement).
    public init(kind: MemoryKind, subject: String, predicate: String? = nil, object: String? = nil, content: String,
                tags: [String] = [], importance: Double = 0.5) {
        self.kind = kind; self.subject = subject; self.predicate = predicate; self.object = object
        self.content = content; self.tags = tags; self.confidence = 1.0; self.importance = importance
        self.sources = []; self.validUntil = nil; self.sessionID = nil; self.taskID = nil; self.links = []
    }
}

public struct MemorySource: WirePayload {
    public var archiveEventID: Int?
    public var memoryUID: UUID?
    public var excerpt: String
    public var trust: Trust
    public var addedBy: String
    public var addedAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case archiveEventID = "archive_event_id", memoryUID = "memory_uid", excerpt, trust
        case addedBy = "added_by", addedAt = "added_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryRecord: WirePayload, Identifiable {
    public var uid: UUID
    public var kind: MemoryKind
    public var subject: String
    public var predicate: String?
    public var object: String?
    public var content: String
    public var status: MemoryStatus
    public var verification: Verification
    public var sensitivity: Sensitivity
    public var confidence: Double
    public var importance: Double
    public var version: Int
    public var tags: [String]
    public var sessionID: UUID?
    public var taskID: UUID?
    public var supersededBy: UUID?
    public var createdBy: String
    public var createdAt: Date
    public var updatedAt: Date
    public var validUntil: Date?
    public var lastAccessedAt: Date?
    public var accessCount: Int
    public var sources: [MemorySource]
    public var id: UUID { uid }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case uid, kind, subject, predicate, object, content, status, verification, sensitivity, confidence
        case importance, version, tags, sessionID = "session_id", taskID = "task_id", supersededBy = "superseded_by"
        case createdBy = "created_by", createdAt = "created_at", updatedAt = "updated_at"
        case validUntil = "valid_until", lastAccessedAt = "last_accessed_at", accessCount = "access_count", sources
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryVersion: WirePayload {
    public var version: Int
    public var content: String
    public var object: String?
    public var status: MemoryStatus
    public var verification: Verification
    public var confidence: Double
    public var importance: Double
    public var changedBy: String
    public var changeReason: String
    public var changedAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case version, content, object, status, verification, confidence, importance
        case changedBy = "changed_by", changeReason = "change_reason", changedAt = "changed_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryLink: WirePayload {
    public var otherUID: UUID
    public var relation: LinkRelation
    public var direction: String
    public var confidence: Double
    enum CodingKeys: String, CodingKey, CaseIterable { case otherUID = "other_uid", relation, direction, confidence }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryDetail: WirePayload {
    public var memory: MemoryRecord
    public var versions: [MemoryVersion]
    public var links: [MemoryLink]
    enum CodingKeys: String, CodingKey, CaseIterable { case memory, versions, links }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryWriteResult: WirePayload {
    public var outcome: WriteOutcome
    public var memory: MemoryRecord?
    public var related: [UUID]
    public var reason: String
    enum CodingKeys: String, CodingKey, CaseIterable { case outcome, memory, related, reason }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryQuery: WirePayload {
    public var text: String
    public var kinds: [MemoryKind]?
    public var statuses: [MemoryStatus]
    public var tags: [String]?
    public var sessionID: UUID?
    public var taskID: UUID?
    public var includeSensitive: Bool
    public var minConfidence: Double
    public var limit: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case text, kinds, statuses, tags, sessionID = "session_id", taskID = "task_id"
        case includeSensitive = "include_sensitive", minConfidence = "min_confidence", limit
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(text: String = "", kinds: [MemoryKind]? = nil, statuses: [MemoryStatus] = [.active],
                includeSensitive: Bool = false, limit: Int = 10) {
        self.text = text; self.kinds = kinds; self.statuses = statuses; self.tags = nil; self.sessionID = nil
        self.taskID = nil; self.includeSensitive = includeSensitive; self.minConfidence = 0; self.limit = limit
    }
}

public struct MemoryHit: WirePayload {
    public var memory: MemoryRecord
    public var score: Double
    public var snippet: String
    public var method: RetrievalMethod
    enum CodingKeys: String, CodingKey, CaseIterable { case memory, score, snippet, method }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ErasureReport: WirePayload {
    public var requestID: UUID
    public var target: ErasureTarget
    public var removed: [String: Int]
    enum CodingKeys: String, CodingKey, CaseIterable { case requestID = "request_id", target, removed }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryRememberPayload: WirePayload {
    public var proposal: MemoryProposal
    enum CodingKeys: String, CodingKey, CaseIterable { case proposal }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(proposal: MemoryProposal) { self.proposal = proposal }
}

public struct MemorySearchPayload: WirePayload {
    public var query: MemoryQuery
    enum CodingKeys: String, CodingKey, CaseIterable { case query }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(query: MemoryQuery) { self.query = query }
}

public struct MemoryRefPayload: WirePayload {
    public var uid: UUID
    enum CodingKeys: String, CodingKey, CaseIterable { case uid }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(uid: UUID) { self.uid = uid }
}

public struct MemoryUpdatePayload: WirePayload {
    public var uid: UUID
    public var content: String?
    public var object: String?
    public var importance: Double?
    public var tags: [String]?
    public var reason: String
    enum CodingKeys: String, CodingKey, CaseIterable { case uid, content, object, importance, tags, reason }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(uid: UUID, content: String? = nil, object: String? = nil, importance: Double? = nil,
                tags: [String]? = nil, reason: String = "corrected by the user") {
        self.uid = uid; self.content = content; self.object = object; self.importance = importance
        self.tags = tags; self.reason = reason
    }
}

public struct MemoryRetractPayload: WirePayload {
    public var uid: UUID
    public var reason: String
    enum CodingKeys: String, CodingKey, CaseIterable { case uid, reason }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(uid: UUID, reason: String) { self.uid = uid; self.reason = reason }
}

public struct MemoryDeletePayload: WirePayload {
    public enum Target: String, Codable, Sendable { case memory, session, event, task }
    public var target: Target
    public var targetID: String
    public var reason: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case target, targetID = "target_id", reason }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(target: Target, targetID: String, reason: String? = nil) {
        self.target = target; self.targetID = targetID; self.reason = reason
    }
}

public struct MemoryExportPayload: WirePayload {
    public var includeArchive: Bool
    public var includeSensitive: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case includeArchive = "include_archive", includeSensitive = "include_sensitive"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(includeArchive: Bool = true, includeSensitive: Bool = false) {
        self.includeArchive = includeArchive; self.includeSensitive = includeSensitive
    }
}

public struct MemoryWriteResultPayload: WirePayload {
    public var result: MemoryWriteResult
    enum CodingKeys: String, CodingKey, CaseIterable { case result }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemorySearchResultPayload: WirePayload {
    public var hits: [MemoryHit]
    enum CodingKeys: String, CodingKey, CaseIterable { case hits }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryDetailPayload: WirePayload {
    public var detail: MemoryDetail
    enum CodingKeys: String, CodingKey, CaseIterable { case detail }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryErasedPayload: WirePayload {
    public var report: ErasureReport
    enum CodingKeys: String, CodingKey, CaseIterable { case report }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct MemoryExportedPayload: WirePayload {
    public var directory: String
    public var files: [String]
    public var memories: Int
    public var events: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case directory, files, memories, events }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Context lifecycle

public enum ContextLevel: String, Codable, Sendable { case ok, prepare, urgent, over }
public enum ConsolidationTrigger: String, Codable, Sendable { case prepare, urgent, manual }
public enum ConsolidationStage: String, Codable, Sendable {
    case started, rawPreserved = "raw_preserved", taskSnapshotted = "task_snapshotted", extracted, validated
    case committed, contextVerified = "context_verified", completed, failed
}

public struct ContextBreakdown: WirePayload {
    public var system: Int
    public var summary: Int
    public var handoff: Int
    public var memories: Int
    public var tools: Int
    public var history: Int
    public var input: Int
    public var reserve: Int
    /// The untrusted screen section (Phase 5).
    public var screen: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case system, summary, handoff, memories, tools, history, input, reserve, screen
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ConsolidationRunInfo: WirePayload {
    public var id: UUID
    public var sessionID: UUID
    public var generation: Int
    public var trigger: ConsolidationTrigger
    public var stage: ConsolidationStage
    public var retireToItem: Int
    public var tokensBefore: Int
    public var tokensAfter: Int?
    public var state: [String: JSONValue]
    public var attempts: Int
    public var error: String?
    public var createdAt: Date
    public var updatedAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, sessionID = "session_id", generation, trigger, stage, retireToItem = "retire_to_item"
        case tokensBefore = "tokens_before", tokensAfter = "tokens_after", state, attempts, error
        case createdAt = "created_at", updatedAt = "updated_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ContextStatus: WirePayload {
    public var sessionID: UUID
    public var generation: Int
    public var modelID: String?
    public var promptTokens: Int
    public var reserveTokens: Int
    public var usedTokens: Int
    public var limitTokens: Int
    public var prepareTokens: Int
    public var urgentTokens: Int
    public var level: ContextLevel
    public var liveMessages: Int
    public var breakdown: ContextBreakdown
    public var growthPerTurn: Int
    public var openRun: ConsolidationRunInfo?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessionID = "session_id", generation, modelID = "model_id", promptTokens = "prompt_tokens"
        case reserveTokens = "reserve_tokens", usedTokens = "used_tokens", limitTokens = "limit_tokens"
        case prepareTokens = "prepare_tokens", urgentTokens = "urgent_tokens", level, liveMessages = "live_messages"
        case breakdown, growthPerTurn = "growth_per_turn", openRun = "open_run"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ConsolidationReport: WirePayload {
    public var runID: UUID
    public var sessionID: UUID
    public var stage: ConsolidationStage
    public var generationClosed: Int?
    public var generationOpened: Int?
    public var retiredMessages: Int
    public var tokensBefore: Int
    public var tokensAfter: Int?
    public var memoriesCreated: Int
    public var memoriesMerged: Int
    public var memoriesConflicting: Int
    public var memoriesRejected: Int
    public var resumed: Bool
    public var fallbackSummary: Bool
    public var error: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case runID = "run_id", sessionID = "session_id", stage, generationClosed = "generation_closed"
        case generationOpened = "generation_opened", retiredMessages = "retired_messages"
        case tokensBefore = "tokens_before", tokensAfter = "tokens_after", memoriesCreated = "memories_created"
        case memoriesMerged = "memories_merged", memoriesConflicting = "memories_conflicting"
        case memoriesRejected = "memories_rejected", resumed, fallbackSummary = "fallback_summary", error
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ContextRefPayload: WirePayload {
    public var sessionID: UUID?
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(sessionID: UUID? = nil) { self.sessionID = sessionID }
}

public struct ContextStatusResultPayload: WirePayload {
    public var status: ContextStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ContextConsolidatedPayload: WirePayload {
    public var report: ConsolidationReport?
    public var status: ContextStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case report, status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Broadcast agent events

/// Progress of an agent task, received by every connected client while the task runs.
public enum AgentEvent: Sendable, Equatable {
    case step(AgentStepEventPayload)
    case task(AgentTaskRecord)

    public var taskID: UUID {
        switch self {
        case .step(let step): step.taskID
        case .task(let task): task.id
        }
    }

    /// Decodes an `agent.step` / `agent.task` event envelope (nil for anything else).
    public init?(_ envelope: ServerEnvelope) {
        guard case .event(let type, let json) = envelope.body else { return nil }
        switch type {
        case CoreEvents.agentStep:
            guard let step = try? json.decode(AgentStepEventPayload.self) else { return nil }
            self = .step(step)
        case CoreEvents.agentTask:
            guard let result = try? json.decode(AgentResultPayload.self) else { return nil }
            self = .task(result.task)
        default:
            return nil
        }
    }
}
