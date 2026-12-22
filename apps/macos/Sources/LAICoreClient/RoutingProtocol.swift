import Foundation

// Hybrid model routing — Swift mirror of the payloads in `lai-contracts` (`components/routing.rs`,
// `ipc_payloads.rs`; see schemas/ipc/v1): `routing.status`, `routing.set_key`, `chat.presence`,
// `chat.set_local_only`.

public enum RoutingRequests {
    public enum Status: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = RoutingStatusPayload
        public static let type = "routing.status"; public static let responseType = "routing.status_result"
    }
    public enum SetKey: CoreRequest {
        public typealias Payload = RoutingSetKeyPayload; public typealias Response = RoutingStatusPayload
        public static let type = "routing.set_key"; public static let responseType = "routing.status_result"
    }
    public enum ChatPresence: CoreRequest {
        public typealias Payload = ChatPresencePayload; public typealias Response = RoutingStatusPayload
        public static let type = "chat.presence"; public static let responseType = "routing.status_result"
    }
    public enum ChatSetLocalOnly: CoreRequest {
        public typealias Payload = ChatSessionRefPayload; public typealias Response = ChatSessionPayload
        public static let type = "chat.set_local_only"; public static let responseType = "chat.session"
    }

    public static let all: [any CoreRequest.Type] = [Status.self, SetKey.self, ChatPresence.self, ChatSetLocalOnly.self]
}

public enum RoutingMode: String, Codable, Sendable, CaseIterable {
    /// Cloud by default; the tiny local model may answer small talk.
    case hybrid
    /// Everything that is not private goes to the cloud first.
    case cloudFirst = "cloud_first"
    /// Nothing is ever sent to a cloud model.
    case localOnly = "local_only"
}

public enum RouteTier: String, Codable, Sendable {
    case tinyLocal = "tiny_local", cloudFree = "cloud_free", heavyLocal = "heavy_local"
}

public enum CloudFailure: String, Codable, Sendable {
    case offline, timeout, rateLimited = "rate_limited", tooLarge = "too_large", server = "server_error"
    case auth, rejected, badResponse = "bad_response"
}

public enum CloudState: String, Codable, Sendable {
    case ready, off, notConfigured = "not_configured", coolingDown = "cooling_down"
}

/// The model that answered, and why it did.
public struct RouteTaken: WirePayload {
    public var tier: RouteTier
    public var modelID: String
    /// The cloud was meant to answer and could not.
    public var fellBack: Bool
    /// A `CloudFailure` when it fell back, else a short name (`cloud`, `private`, `local_only_mode`, …).
    public var reason: String
    enum CodingKeys: String, CodingKey, CaseIterable { case tier, modelID = "model_id", fellBack = "fell_back", reason }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(tier: RouteTier, modelID: String, fellBack: Bool, reason: String) {
        self.tier = tier
        self.modelID = modelID
        self.fellBack = fellBack
        self.reason = reason
    }
}

/// The cloud provider. Never the key itself.
public struct CloudStatus: WirePayload {
    public var state: CloudState
    /// `groq`, `openrouter`, `gemini` or `custom`.
    public var provider: String
    public var baseURL: String
    public var modelID: String
    public var keySaved: Bool
    public var lastFailure: CloudFailure?
    public var retryAt: Date?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case state, provider, baseURL = "base_url", modelID = "model_id", keySaved = "key_saved"
        case lastFailure = "last_failure", retryAt = "retry_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct RoutingStatus: WirePayload {
    public var mode: RoutingMode
    /// The model answering now, or the last one that did.
    public var route: RouteTaken?
    /// A reply is being written on `route`.
    public var active: Bool
    public var cloud: CloudStatus
    /// The tiny model's slot.
    public var router: ModelStatus
    /// The large local model's slot.
    public var worker: ModelStatus
    public var routerModelID: String?
    public var workerModelID: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case mode, route, active, cloud, router, worker
        case routerModelID = "router_model_id", workerModelID = "worker_model_id"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct RoutingStatusPayload: WirePayload {
    public var status: RoutingStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// Save (or with `key` nil remove) a cloud provider's API key; it goes to the Keychain only.
public struct RoutingSetKeyPayload: WirePayload {
    public var provider: String
    public var key: String?
    public init(provider: String, key: String?) {
        self.provider = provider
        self.key = key
    }
    enum CodingKeys: String, CodingKey, CaseIterable { case provider, key }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(provider, forKey: .provider)
        try c.encode(key, forKey: .key)
    }
}

/// Whether the chat window is open: open warms the tiny model up, closed frees it.
public struct ChatPresencePayload: WirePayload {
    public var open: Bool
    public init(open: Bool) { self.open = open }
    enum CodingKeys: String, CodingKey, CaseIterable { case open }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ChatSessionRefPayload: WirePayload {
    public var sessionID: UUID
    public init(sessionID: UUID) { self.sessionID = sessionID }
    enum CodingKeys: String, CodingKey, CaseIterable { case sessionID = "session_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
