import Foundation

// Phase 7 messages — Swift mirror of the Task Scheduler and Computer Control payloads in
// `lai-contracts` (`ipc_payloads.rs`, `components/scheduler.rs`, `components/automation.rs`;
// see schemas/ipc/v1).

public enum Phase7Requests {
    public enum SchedulerList: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = SchedulerListResultPayload
        public static let type = "scheduler.list"; public static let responseType = "scheduler.list_result"
    }
    public enum SchedulerCreate: CoreRequest {
        public typealias Payload = TaskSpec; public typealias Response = SchedulerTaskPayload
        public static let type = "scheduler.create"; public static let responseType = "scheduler.task"
    }
    public enum SchedulerUpdate: CoreRequest {
        public typealias Payload = TaskUpdate; public typealias Response = SchedulerTaskPayload
        public static let type = "scheduler.update"; public static let responseType = "scheduler.task"
    }
    public enum SchedulerCancel: CoreRequest {
        public typealias Payload = SchedulerTaskRefPayload; public typealias Response = SchedulerTaskPayload
        public static let type = "scheduler.cancel"; public static let responseType = "scheduler.task"
    }
    public enum SchedulerRuns: CoreRequest {
        public typealias Payload = SchedulerRunsPayload; public typealias Response = SchedulerRunsResultPayload
        public static let type = "scheduler.runs"; public static let responseType = "scheduler.runs_result"
    }
    public enum AutomationStatus: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = AutomationStatusResultPayload
        public static let type = "automation.status"; public static let responseType = "automation.status_result"
    }
    public enum AutomationAdapters: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = AutomationAdaptersResultPayload
        public static let type = "automation.adapters"; public static let responseType = "automation.adapters_result"
    }
    public enum AutomationRequestPermission: CoreRequest {
        public typealias Payload = AutomationRequestPermissionPayload; public typealias Response = AutomationPermissionResultPayload
        public static let type = "automation.request_permission"; public static let responseType = "automation.permission_result"
    }

    public static let all: [any CoreRequest.Type] = [
        SchedulerList.self, SchedulerCreate.self, SchedulerUpdate.self, SchedulerCancel.self,
        SchedulerRuns.self, AutomationStatus.self, AutomationAdapters.self,
        AutomationRequestPermission.self,
    ]
}

// MARK: - Scheduler models

public enum TaskStatus: String, Codable, Sendable {
    case scheduled, running, succeeded, failed, cancelled, paused, interrupted, skipped
}

public enum TaskRunStatus: String, Codable, Sendable {
    case running, succeeded, failed, skipped, interrupted, cancelled
}

public struct TaskTrigger: WirePayload {
    public var runAt: Date?
    public var intervalSeconds: Int?
    public var cron: String?
    public var timezone: String
    public init(runAt: Date? = nil, intervalSeconds: Int? = nil, cron: String? = nil, timezone: String = "Asia/Seoul") {
        self.runAt = runAt; self.intervalSeconds = intervalSeconds; self.cron = cron; self.timezone = timezone
    }
    /// One-shot at `runAt`.
    public static func once(_ date: Date) -> TaskTrigger { TaskTrigger(runAt: date) }
    /// Every `seconds` seconds.
    public static func interval(_ seconds: Int) -> TaskTrigger { TaskTrigger(intervalSeconds: seconds) }
    /// A 5-field cron expression in `timezone`.
    public static func cron(_ expression: String, timezone: String = "Asia/Seoul") -> TaskTrigger {
        TaskTrigger(cron: expression, timezone: timezone)
    }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case runAt = "run_at", intervalSeconds = "interval_seconds", cron, timezone
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct RetryPolicy: WirePayload {
    public var maxAttempts: Int
    public var backoffSeconds: Int
    public init(maxAttempts: Int = 3, backoffSeconds: Int = 60) {
        self.maxAttempts = maxAttempts; self.backoffSeconds = backoffSeconds
    }
    enum CodingKeys: String, CodingKey, CaseIterable { case maxAttempts = "max_attempts", backoffSeconds = "backoff_seconds" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct TaskSpec: WirePayload {
    public var name: String
    /// `agent_goal`, `backup` or `reminder`.
    public var kind: String
    public var trigger: TaskTrigger
    public var arguments: [String: JSONValue]
    public var maxRuntimeSeconds: Int
    public var expiresAt: Date?
    public var priority: Int
    public var enabled: Bool
    public var retry: RetryPolicy
    public var idempotencyKey: String?
    public init(name: String, kind: String, trigger: TaskTrigger, arguments: [String: JSONValue] = [:],
                maxRuntimeSeconds: Int = 600, expiresAt: Date? = nil, priority: Int = 3,
                enabled: Bool = true, retry: RetryPolicy = RetryPolicy(), idempotencyKey: String? = nil) {
        self.name = name; self.kind = kind; self.trigger = trigger; self.arguments = arguments
        self.maxRuntimeSeconds = maxRuntimeSeconds; self.expiresAt = expiresAt; self.priority = priority
        self.enabled = enabled; self.retry = retry; self.idempotencyKey = idempotencyKey
    }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case name, kind, trigger, arguments, maxRuntimeSeconds = "max_runtime_seconds"
        case expiresAt = "expires_at", priority, enabled, retry, idempotencyKey = "idempotency_key"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// Fields `scheduler.update` may change. `nil` keeps the stored value; set `clearExpiresAt` to
/// `true` (or send `expires_at: null`) to clear an existing expiry.
public struct TaskUpdate: WirePayload {
    public var taskID: UUID
    public var name: String?
    public var trigger: TaskTrigger?
    public var arguments: [String: JSONValue]?
    public var priority: Int?
    public var enabled: Bool?
    public var paused: Bool?
    public var expiresAt: Date?
    /// `true` clears the stored `expires_at` (a `nil` `expiresAt` is omitted and keeps it).
    public var clearExpiresAt: Bool?
    public var retry: RetryPolicy?
    public var maxRuntimeSeconds: Int?
    public init(taskID: UUID, name: String? = nil, trigger: TaskTrigger? = nil,
                arguments: [String: JSONValue]? = nil, priority: Int? = nil, enabled: Bool? = nil,
                paused: Bool? = nil, expiresAt: Date? = nil, clearExpiresAt: Bool? = nil,
                retry: RetryPolicy? = nil, maxRuntimeSeconds: Int? = nil) {
        self.taskID = taskID; self.name = name; self.trigger = trigger; self.arguments = arguments
        self.priority = priority; self.enabled = enabled; self.paused = paused
        self.expiresAt = expiresAt; self.clearExpiresAt = clearExpiresAt
        self.retry = retry; self.maxRuntimeSeconds = maxRuntimeSeconds
    }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case taskID = "task_id", name, trigger, arguments, priority, enabled, paused
        case expiresAt = "expires_at", clearExpiresAt = "clear_expires_at"
        case retry, maxRuntimeSeconds = "max_runtime_seconds"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))

    /// Only the fields that are set, and the task id in the core's lowercase form
    /// (`JSONEncoder` writes a `UUID` in uppercase).
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(taskID.uuidString.lowercased(), forKey: .taskID)
        try c.encodeIfPresent(name, forKey: .name)
        try c.encodeIfPresent(trigger, forKey: .trigger)
        try c.encodeIfPresent(arguments, forKey: .arguments)
        try c.encodeIfPresent(priority, forKey: .priority)
        try c.encodeIfPresent(enabled, forKey: .enabled)
        try c.encodeIfPresent(paused, forKey: .paused)
        try c.encodeIfPresent(expiresAt, forKey: .expiresAt)
        try c.encodeIfPresent(clearExpiresAt, forKey: .clearExpiresAt)
        try c.encodeIfPresent(retry, forKey: .retry)
        try c.encodeIfPresent(maxRuntimeSeconds, forKey: .maxRuntimeSeconds)
    }
}

public struct ScheduledTask: WirePayload, Identifiable {
    public var id: UUID
    public var spec: TaskSpec
    public var status: TaskStatus
    public var paused: Bool
    public var nextRunAt: Date?
    public var lastRunAt: Date?
    public var attempts: Int
    public var lastError: String?
    public var runCount: Int
    public var createdAt: Date
    public var updatedAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, spec, status, paused, nextRunAt = "next_run_at", lastRunAt = "last_run_at"
        case attempts, lastError = "last_error", runCount = "run_count"
        case createdAt = "created_at", updatedAt = "updated_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct TaskRun: WirePayload, Identifiable {
    public var id: UUID
    public var taskID: UUID
    public var scheduledFor: Date
    public var attempt: Int
    public var status: TaskRunStatus
    public var startedAt: Date
    public var finishedAt: Date?
    public var error: String?
    public var result: JSONValue
    public var agentTaskID: UUID?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, taskID = "task_id", scheduledFor = "scheduled_for", attempt, status
        case startedAt = "started_at", finishedAt = "finished_at", error, result
        case agentTaskID = "agent_task_id"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct TaskKindInfo: WirePayload, Identifiable {
    public var id: String
    public var title: String
    public var description: String
    public var argumentsSchema: [String: JSONValue]
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, title, description, argumentsSchema = "arguments_schema"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SchedulerTaskRefPayload: WirePayload {
    public var taskID: UUID
    public init(taskID: UUID) { self.taskID = taskID }
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SchedulerRunsPayload: WirePayload {
    public var taskID: UUID?
    public var limit: Int
    public init(taskID: UUID? = nil, limit: Int = 50) { self.taskID = taskID; self.limit = limit }
    enum CodingKeys: String, CodingKey, CaseIterable { case taskID = "task_id", limit }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SchedulerListResultPayload: WirePayload {
    public var tasks: [ScheduledTask]
    public var kinds: [TaskKindInfo]
    enum CodingKeys: String, CodingKey, CaseIterable { case tasks, kinds }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SchedulerTaskPayload: WirePayload {
    public var task: ScheduledTask
    enum CodingKeys: String, CodingKey, CaseIterable { case task }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SchedulerRunsResultPayload: WirePayload {
    public var runs: [TaskRun]
    enum CodingKeys: String, CodingKey, CaseIterable { case runs }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Automation models

public enum AutomationActionId: String, Codable, Sendable, CaseIterable {
    case openApp = "open_app", createNote = "create_note", runShortcut = "run_shortcut"
}

public struct AutomationPermissionState: WirePayload {
    public var accessibility: Bool
    public var automationTargets: [String]
    enum CodingKeys: String, CodingKey, CaseIterable {
        case accessibility, automationTargets = "automation_targets"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AppInfo: WirePayload, Identifiable {
    public var bundleID: String
    public var name: String
    public var running: Bool
    public var id: String { bundleID }
    enum CodingKeys: String, CodingKey, CaseIterable { case bundleID = "bundle_id", name, running }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ShortcutInfo: WirePayload, Identifiable {
    public var name: String
    public var id: String { name }
    enum CodingKeys: String, CodingKey, CaseIterable { case name }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationAdapter: WirePayload, Identifiable {
    public var id: AutomationActionId
    public var title: String
    public var description: String
    public var sideEffect: Bool
    public var argumentsSchema: [String: JSONValue]
    public var requiresPermission: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, title, description, sideEffect = "side_effect"
        case argumentsSchema = "arguments_schema", requiresPermission = "requires_permission"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationStatus: WirePayload {
    public var available: Bool
    public var executable: String?
    public var helperRunning: Bool
    public var permissionState: AutomationPermissionState
    public var userActive: Bool
    public var idleSeconds: Double?
    public var pausedForUser: Bool
    public var adapterCount: Int
    public var shortcuts: [ShortcutInfo]
    public var apps: [AppInfo]
    public var lastError: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case available, executable, helperRunning = "helper_running"
        case permissionState = "permission_state", userActive = "user_active"
        case idleSeconds = "idle_seconds", pausedForUser = "paused_for_user"
        case adapterCount = "adapter_count", shortcuts, apps, lastError = "last_error"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationStatusResultPayload: WirePayload {
    public var status: AutomationStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationAdaptersResultPayload: WirePayload {
    public var adapters: [AutomationAdapter]
    enum CodingKeys: String, CodingKey, CaseIterable { case adapters }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationRequestPermissionPayload: WirePayload {
    public var target: String
    public init(target: String) { self.target = target }
    enum CodingKeys: String, CodingKey, CaseIterable { case target }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AutomationPermissionResultPayload: WirePayload {
    public var state: AutomationPermissionState
    enum CodingKeys: String, CodingKey, CaseIterable { case state }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
