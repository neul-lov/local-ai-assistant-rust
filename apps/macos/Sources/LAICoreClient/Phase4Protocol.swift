import Foundation

// Phase 4 messages — Swift mirror of the browser manager and native UI push channel payloads in
// `lai-contracts` `ipc_payloads.rs` (see schemas/ipc/v1).

public enum Phase4Requests {
    public enum BrowserSessions: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = BrowserSessionsResultPayload
        public static let type = "browser.sessions"; public static let responseType = "browser.sessions_result"
    }
    public enum BrowserCloseSession: CoreRequest {
        public typealias Payload = BrowserCloseSessionPayload; public typealias Response = BrowserSessionClosedPayload
        public static let type = "browser.close_session"; public static let responseType = "browser.session_closed"
    }
    /// Subscribes this connection to `ui.notification` push events (carrying this request's id) and
    /// replays what is still unacknowledged in the outbox (kept 600 s) after `afterSeq`.
    public enum UISubscribe: CoreRequest {
        public typealias Payload = UISubscribePayload; public typealias Response = UISubscribedPayload
        public static let type = "ui.subscribe"; public static let responseType = "ui.subscribed"
    }
    public enum UIAck: CoreRequest {
        public typealias Payload = UIAckPayload; public typealias Response = UIAckedPayload
        public static let type = "ui.ack"; public static let responseType = "ui.acked"
    }

    public static let all: [any CoreRequest.Type] = [
        BrowserSessions.self, BrowserCloseSession.self, UISubscribe.self, UIAck.self,
    ]
}

// MARK: - Browser

public enum BrowserSessionState: String, Codable, Sendable { case ready, busy, closed }

public struct BrowserSessionInfo: WirePayload, Identifiable {
    public var id: UUID
    public var owner: String
    public var taskID: UUID?
    public var state: BrowserSessionState
    public var url: String
    public var title: String
    public var approvedOrigins: [String]
    public var createdAt: Date
    public var lastUsedAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, owner, taskID = "task_id", state, url, title, approvedOrigins = "approved_origins"
        case createdAt = "created_at", lastUsedAt = "last_used_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// Browser memory is measured and limited on its own: it never counts toward the model budget.
public struct BrowserMemory: WirePayload {
    public var measuredBytes: Int?
    public var limitBytes: Int
    public var processes: Int
    public var countsTowardModelBudget: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case measuredBytes = "measured_bytes", limitBytes = "limit_bytes", processes
        case countsTowardModelBudget = "counts_toward_model_budget"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct BrowserStatus: WirePayload {
    public var enabled: Bool
    public var available: Bool
    /// nil when no Chromium was found on this Mac.
    public var backend: String?
    public var executable: String?
    public var workerPID: Int?
    public var sessions: [BrowserSessionInfo]
    public var memory: BrowserMemory
    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled, available, backend, executable, workerPID = "worker_pid", sessions, memory
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct BrowserSessionsResultPayload: WirePayload {
    public var status: BrowserStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct BrowserCloseSessionPayload: WirePayload {
    public var sessionID: UUID
    public init(sessionID: UUID) { self.sessionID = sessionID }
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct BrowserSessionClosedPayload: WirePayload {
    public var sessionID: UUID
    public var closed: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id", closed }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Native UI push channel

public enum UINotificationKind: String, Codable, Sendable {
    case approvalRequired = "approval_required", approvalResolved = "approval_resolved"
    case taskUpdate = "task_update", browser, system
}

public enum NotificationLevel: String, Codable, Sendable { case info, warning, error }

public struct UIPushNotification: WirePayload, Identifiable {
    public var seq: Int
    public var id: UUID
    public var kind: UINotificationKind
    public var level: NotificationLevel
    public var title: String
    public var body: String
    public var approvalID: UUID?
    public var taskID: UUID?
    public var confirm: Bool
    public var createdAt: Date
    public var expiresAt: Date
    /// The `ui.show_notifications` setting when it was sent: post a macOS notification.
    public var showSystemNotification: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case seq, id, kind, level, title, body, approvalID = "approval_id", taskID = "task_id", confirm
        case createdAt = "created_at", expiresAt = "expires_at", showSystemNotification = "show_system_notification"
    }
    public init(seq: Int, id: UUID = UUID(), kind: UINotificationKind, level: NotificationLevel = .info, title: String,
                body: String, approvalID: UUID? = nil, taskID: UUID? = nil, confirm: Bool = false,
                createdAt: Date = Date(), expiresAt: Date = Date().addingTimeInterval(600),
                showSystemNotification: Bool = true) {
        self.seq = seq; self.id = id; self.kind = kind; self.level = level; self.title = title; self.body = body
        self.approvalID = approvalID; self.taskID = taskID; self.confirm = confirm; self.createdAt = createdAt
        self.expiresAt = expiresAt; self.showSystemNotification = showSystemNotification
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct UISubscribePayload: WirePayload {
    public var afterSeq: Int
    public init(afterSeq: Int = 0) { self.afterSeq = afterSeq }
    enum CodingKeys: String, CodingKey, CaseIterable { case afterSeq = "after_seq" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct UISubscribedPayload: WirePayload {
    public var lastSeq: Int
    public var notifications: [UIPushNotification]
    public var disconnectGraceSeconds: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case lastSeq = "last_seq", notifications, disconnectGraceSeconds = "disconnect_grace_seconds"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct UINotificationPayload: WirePayload {
    public var notification: UIPushNotification
    enum CodingKeys: String, CodingKey, CaseIterable { case notification }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct UIAckPayload: WirePayload {
    public var seqs: [Int]
    public init(seqs: [Int]) { self.seqs = seqs }
    enum CodingKeys: String, CodingKey, CaseIterable { case seqs }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct UIAckedPayload: WirePayload {
    public var acked: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case acked }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
