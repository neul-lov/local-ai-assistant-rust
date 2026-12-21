import Foundation

/// IPC protocol v1 — Swift mirror of `lai-contracts` `ipc.rs` (see schemas/ipc/v1).
public enum WireProtocol {
    public static let version = 1
    public static let nilRequestID = UUID(uuidString: "00000000-0000-0000-0000-000000000000")!
    public static let defaultMaxFrameBytes = 1024 * 1024
    public static let maxTimeoutMs = 600_000
}

// MARK: - Strict key checking

struct AnyCodingKey: CodingKey {
    var stringValue: String
    var intValue: Int?
    init(stringValue: String) { self.stringValue = stringValue }
    init?(intValue: Int) {
        self.stringValue = String(intValue)
        self.intValue = intValue
    }
}

/// A Codable payload whose JSON object must not contain keys beyond `wireKeys`.
public protocol WirePayload: Codable, Sendable, Equatable {
    static var wireKeys: Set<String> { get }
}

func rejectUnknownKeys(_ decoder: Decoder, allowed: Set<String>, context: String) throws {
    let container = try decoder.container(keyedBy: AnyCodingKey.self)
    let unknown = Set(container.allKeys.map(\.stringValue)).subtracting(allowed)
    if !unknown.isEmpty {
        throw CoreClientError.invalidMessage("\(context): unexpected keys \(unknown.sorted())")
    }
}

/// Decodes `T` and enforces its closed key set.
struct Strict<T: WirePayload>: Decodable {
    let value: T
    init(from decoder: Decoder) throws {
        try rejectUnknownKeys(decoder, allowed: T.wireKeys, context: String(describing: T.self))
        value = try T(from: decoder)
    }
}

// MARK: - Error codes

/// Stable error codes. Unknown codes from a newer server decode as `.unknown`.
public enum ErrorCode: Equatable, Hashable, Sendable, Codable, CustomStringConvertible {
    case badFrame, frameTooLarge, unsupportedProtocolVersion, validationFailed, unknownMessageType
    case protocolViolation, duplicateRequestID
    case authRequired, authFailed, peerRejected
    case timeout, cancelled, resourceExhausted, shuttingDown
    case notFound, permissionDenied
    case storageError, databaseCorrupt, migrationFailed
    case configInvalid, lifecycleError, internalError
    case conflict, suspended
    case modelNotLoaded, modelLoadFailed, modelCrashed, modelError, memoryCapExceeded, contextOverflow
    case browserUnavailable, browserError
    case automationUnavailable, userActive, permissionNotGranted, actionNotAllowed
    case unknown(String)

    public static let allKnown: [ErrorCode] = [
        .badFrame, .frameTooLarge, .unsupportedProtocolVersion, .validationFailed, .unknownMessageType, .protocolViolation, .duplicateRequestID, .authRequired, .authFailed, .peerRejected, .timeout, .cancelled, .resourceExhausted, .shuttingDown, .notFound, .permissionDenied, .storageError, .databaseCorrupt, .migrationFailed, .configInvalid, .lifecycleError, .internalError,
        .conflict, .suspended, .modelNotLoaded, .modelLoadFailed, .modelCrashed, .modelError,
        .memoryCapExceeded, .contextOverflow, .browserUnavailable, .browserError,
        .automationUnavailable, .userActive, .permissionNotGranted, .actionNotAllowed,
    ]

    public var rawValue: String {
        switch self {
        case .badFrame: "BAD_FRAME"
        case .frameTooLarge: "FRAME_TOO_LARGE"
        case .unsupportedProtocolVersion: "UNSUPPORTED_PROTOCOL_VERSION"
        case .validationFailed: "VALIDATION_FAILED"
        case .unknownMessageType: "UNKNOWN_MESSAGE_TYPE"
        case .protocolViolation: "PROTOCOL_VIOLATION"
        case .duplicateRequestID: "DUPLICATE_REQUEST_ID"
        case .authRequired: "AUTH_REQUIRED"
        case .authFailed: "AUTH_FAILED"
        case .peerRejected: "PEER_REJECTED"
        case .timeout: "TIMEOUT"
        case .cancelled: "CANCELLED"
        case .resourceExhausted: "RESOURCE_EXHAUSTED"
        case .shuttingDown: "SHUTTING_DOWN"
        case .notFound: "NOT_FOUND"
        case .permissionDenied: "PERMISSION_DENIED"
        case .storageError: "STORAGE_ERROR"
        case .databaseCorrupt: "DATABASE_CORRUPT"
        case .migrationFailed: "MIGRATION_FAILED"
        case .configInvalid: "CONFIG_INVALID"
        case .lifecycleError: "LIFECYCLE_ERROR"
        case .internalError: "INTERNAL_ERROR"
        case .conflict: "CONFLICT"
        case .suspended: "SUSPENDED"
        case .modelNotLoaded: "MODEL_NOT_LOADED"
        case .modelLoadFailed: "MODEL_LOAD_FAILED"
        case .modelCrashed: "MODEL_CRASHED"
        case .modelError: "MODEL_ERROR"
        case .memoryCapExceeded: "MEMORY_CAP_EXCEEDED"
        case .contextOverflow: "CONTEXT_OVERFLOW"
        case .browserUnavailable: "BROWSER_UNAVAILABLE"
        case .browserError: "BROWSER_ERROR"
        case .automationUnavailable: "AUTOMATION_UNAVAILABLE"
        case .userActive: "USER_ACTIVE"
        case .permissionNotGranted: "PERMISSION_NOT_GRANTED"
        case .actionNotAllowed: "ACTION_NOT_ALLOWED"
        case .unknown(let raw): raw
        }
    }

    public init(rawValue: String) {
        self = Self.allKnown.first { $0.rawValue == rawValue } ?? .unknown(rawValue)
    }

    public var description: String { rawValue }

    public init(from decoder: Decoder) throws {
        self.init(rawValue: try decoder.singleValueContainer().decode(String.self))
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(rawValue)
    }

    public static func == (lhs: ErrorCode, rhs: ErrorCode) -> Bool { lhs.rawValue == rhs.rawValue }
    public func hash(into hasher: inout Hasher) { hasher.combine(rawValue) }
}

// MARK: - JSON value (for error details)

public enum JSONValue: Codable, Sendable, Equatable {
    case null, bool(Bool), number(Double), string(String), array([JSONValue]), object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let n = try? c.decode(Double.self) { self = .number(n) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else if let a = try? c.decode([JSONValue].self) { self = .array(a) }
        else { self = .object(try c.decode([String: JSONValue].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let b): try c.encode(b)
        case .number(let n): try c.encode(n)
        case .string(let s): try c.encode(s)
        case .array(let a): try c.encode(a)
        case .object(let o): try c.encode(o)
        }
    }
}

// MARK: - Payloads

public struct EmptyPayload: WirePayload {
    public static let wireKeys: Set<String> = []
    public init() {}
}

public struct AuthHelloPayload: WirePayload {
    public var token: String
    public var clientName: String
    public var clientVersion: String
    enum CodingKeys: String, CodingKey, CaseIterable {
        case token, clientName = "client_name", clientVersion = "client_version"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(token: String, clientName: String, clientVersion: String) {
        self.token = token
        self.clientName = clientName
        self.clientVersion = clientVersion
    }
}

public struct AuthOkPayload: WirePayload {
    public var sessionID: UUID
    public var serverVersion: String
    public var protocolVersion: Int
    public var maxFrameBytes: Int
    public var defaultTimeoutMs: Int
    public var maxTimeoutMs: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case sessionID = "session_id", serverVersion = "server_version", protocolVersion = "protocol_version"
        case maxFrameBytes = "max_frame_bytes", defaultTimeoutMs = "default_timeout_ms", maxTimeoutMs = "max_timeout_ms"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct PingPayload: WirePayload {
    public var nonce: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case nonce }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(nonce: String? = nil) { self.nonce = nonce }
}

public struct PongPayload: WirePayload {
    public var nonce: String?
    public var serverTime: Date
    enum CodingKeys: String, CodingKey, CaseIterable { case nonce, serverTime = "server_time" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public enum ComponentState: String, Codable, Sendable {
    case created, starting, running, stopping, stopped, failed
}

public struct ComponentHealth: WirePayload, Identifiable {
    public var name: String
    public var state: ComponentState
    public var healthy: Bool
    public var detail: String?
    public var id: String { name }
    enum CodingKeys: String, CodingKey, CaseIterable { case name, state, healthy, detail }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(from decoder: Decoder) throws {
        try rejectUnknownKeys(decoder, allowed: Self.wireKeys, context: "ComponentHealth")
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        state = try c.decode(ComponentState.self, forKey: .state)
        healthy = try c.decode(Bool.self, forKey: .healthy)
        detail = try c.decodeIfPresent(String.self, forKey: .detail)
    }
}

public enum OverallHealth: String, Codable, Sendable { case ok, degraded, failing }

public struct HealthReportPayload: WirePayload {
    public var status: OverallHealth
    public var uptimeSeconds: Double
    public var serverVersion: String
    public var components: [ComponentHealth]
    enum CodingKeys: String, CodingKey, CaseIterable {
        case status, uptimeSeconds = "uptime_seconds", serverVersion = "server_version", components
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct CancelPayload: WirePayload {
    public var targetRequestID: UUID
    enum CodingKeys: String, CodingKey, CaseIterable { case targetRequestID = "target_request_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public init(targetRequestID: UUID) { self.targetRequestID = targetRequestID }
}

public struct CancelAckPayload: WirePayload {
    public var targetRequestID: UUID
    public var cancelled: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case targetRequestID = "target_request_id", cancelled }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct BackupResultPayload: WirePayload {
    public var backupFile: String
    public var sizeBytes: Int
    public var createdAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case backupFile = "backup_file", sizeBytes = "size_bytes", createdAt = "created_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ErrorPayload: WirePayload, Error {
    public var code: ErrorCode
    public var message: String
    public var retryable: Bool
    public var details: [String: JSONValue]
    enum CodingKeys: String, CodingKey, CaseIterable { case code, message, retryable, details }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

// MARK: - Message bodies

public enum ClientBody: Sendable, Equatable {
    case authHello(AuthHelloPayload)
    case ping(PingPayload)
    case health
    case cancel(CancelPayload)
    case backup
    /// Any Phase 2 request (see `CoreRequests`); the payload is already in wire form.
    case call(type: String, payload: JSONValue)

    public static func request<R: CoreRequest>(_ kind: R.Type, _ payload: R.Payload) throws -> ClientBody {
        .call(type: R.type, payload: try JSONValue(encoding: payload))
    }

    public var type: String {
        switch self {
        case .authHello: "auth.hello"
        case .ping: "system.ping"
        case .health: "system.health"
        case .cancel: "request.cancel"
        case .backup: "storage.backup"
        case .call(let type, _): type
        }
    }
}

public enum ServerBody: Sendable, Equatable {
    case authOk(AuthOkPayload)
    case pong(PongPayload)
    case healthReport(HealthReportPayload)
    case cancelAck(CancelAckPayload)
    case backupResult(BackupResultPayload)
    case error(ErrorPayload)
    /// A Phase 2 terminal response (validated against its payload type on decode).
    case response(type: String, payload: JSONValue)
    /// A streamed event (e.g. `chat.delta`) that precedes the terminal response.
    case event(type: String, payload: JSONValue)

    public var isEvent: Bool { if case .event = self { true } else { false } }

    public var type: String {
        switch self {
        case .authOk: "auth.ok"
        case .pong: "system.pong"
        case .healthReport: "system.health_report"
        case .cancelAck: "request.cancel_ack"
        case .backupResult: "storage.backup_result"
        case .error: "error"
        case .response(let type, _), .event(let type, _): type
        }
    }
}

// MARK: - Envelopes

enum EnvelopeKeys: String, CodingKey, CaseIterable {
    case protocolVersion = "protocol_version", type, requestID = "request_id", timestamp
    case timeoutMs = "timeout_ms", payload
}

private func decodeVersionAndType(_ c: KeyedDecodingContainer<EnvelopeKeys>) throws -> String {
    let version = try c.decode(Int.self, forKey: .protocolVersion)
    guard version == WireProtocol.version else {
        throw CoreClientError.unsupportedProtocolVersion(version)
    }
    return try c.decode(String.self, forKey: .type)
}

/// Client → server message.
public struct ClientEnvelope: Codable, Sendable, Equatable {
    public var requestID: UUID
    public var timestamp: Date
    public var timeoutMs: Int?
    public var body: ClientBody

    public init(requestID: UUID = UUID(), timestamp: Date = Date(), timeoutMs: Int? = nil, body: ClientBody) {
        self.requestID = requestID
        self.timestamp = timestamp
        self.timeoutMs = timeoutMs
        self.body = body
    }

    public init(from decoder: Decoder) throws {
        try rejectUnknownKeys(decoder, allowed: Set(EnvelopeKeys.allCases.map(\.rawValue)), context: "envelope")
        let c = try decoder.container(keyedBy: EnvelopeKeys.self)
        let type = try decodeVersionAndType(c)
        requestID = try c.decode(UUID.self, forKey: .requestID)
        timestamp = try c.decode(Date.self, forKey: .timestamp)
        timeoutMs = try c.decodeIfPresent(Int.self, forKey: .timeoutMs)
        switch type {
        case "auth.hello": body = .authHello(try c.decode(Strict<AuthHelloPayload>.self, forKey: .payload).value)
        case "system.ping": body = .ping(try c.decode(Strict<PingPayload>.self, forKey: .payload).value)
        case "system.health":
            _ = try c.decode(Strict<EmptyPayload>.self, forKey: .payload)
            body = .health
        case "request.cancel": body = .cancel(try c.decode(Strict<CancelPayload>.self, forKey: .payload).value)
        case "storage.backup":
            _ = try c.decode(Strict<EmptyPayload>.self, forKey: .payload)
            body = .backup
        default:
            guard let request = WireRegistry.requests[type] else { throw CoreClientError.unknownMessageType(type) }
            let payload = try c.decode(JSONValue.self, forKey: .payload)
            try request.validateRequestPayload(try payload.data())
            body = .call(type: type, payload: payload)
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: EnvelopeKeys.self)
        try c.encode(WireProtocol.version, forKey: .protocolVersion)
        try c.encode(body.type, forKey: .type)
        try c.encode(requestID.uuidString.lowercased(), forKey: .requestID)
        try c.encode(timestamp, forKey: .timestamp)
        try c.encodeIfPresent(timeoutMs, forKey: .timeoutMs)
        switch body {
        case .authHello(let p): try c.encode(p, forKey: .payload)
        case .ping(let p): try c.encode(p, forKey: .payload)
        case .health, .backup: try c.encode(EmptyPayload(), forKey: .payload)
        case .cancel(let p): try c.encode(p, forKey: .payload)
        case .call(_, let payload): try c.encode(payload, forKey: .payload)
        }
    }
}

/// Server → client message.
public struct ServerEnvelope: Codable, Sendable, Equatable {
    public var requestID: UUID
    public var timestamp: Date
    public var body: ServerBody

    public init(requestID: UUID, timestamp: Date, body: ServerBody) {
        self.requestID = requestID
        self.timestamp = timestamp
        self.body = body
    }

    public init(from decoder: Decoder) throws {
        let allowed = Set(EnvelopeKeys.allCases.map(\.rawValue)).subtracting([EnvelopeKeys.timeoutMs.rawValue])
        try rejectUnknownKeys(decoder, allowed: allowed, context: "envelope")
        let c = try decoder.container(keyedBy: EnvelopeKeys.self)
        let type = try decodeVersionAndType(c)
        requestID = try c.decode(UUID.self, forKey: .requestID)
        timestamp = try c.decode(Date.self, forKey: .timestamp)
        switch type {
        case "auth.ok": body = .authOk(try c.decode(Strict<AuthOkPayload>.self, forKey: .payload).value)
        case "system.pong": body = .pong(try c.decode(Strict<PongPayload>.self, forKey: .payload).value)
        case "system.health_report":
            body = .healthReport(try c.decode(Strict<HealthReportPayload>.self, forKey: .payload).value)
        case "request.cancel_ack": body = .cancelAck(try c.decode(Strict<CancelAckPayload>.self, forKey: .payload).value)
        case "storage.backup_result":
            body = .backupResult(try c.decode(Strict<BackupResultPayload>.self, forKey: .payload).value)
        case "error": body = .error(try c.decode(Strict<ErrorPayload>.self, forKey: .payload).value)
        default:
            let payload = try c.decode(JSONValue.self, forKey: .payload)
            if CoreEvents.all.contains(type) {
                try WireRegistry.validateEvent(type: type, payload: try payload.data())
                body = .event(type: type, payload: payload)
            } else if let request = WireRegistry.responses[type] {
                try request.validateResponsePayload(try payload.data())
                body = .response(type: type, payload: payload)
            } else {
                throw CoreClientError.unknownMessageType(type)
            }
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: EnvelopeKeys.self)
        try c.encode(WireProtocol.version, forKey: .protocolVersion)
        try c.encode(body.type, forKey: .type)
        try c.encode(requestID.uuidString.lowercased(), forKey: .requestID)
        try c.encode(timestamp, forKey: .timestamp)
        switch body {
        case .authOk(let p): try c.encode(p, forKey: .payload)
        case .pong(let p): try c.encode(p, forKey: .payload)
        case .healthReport(let p): try c.encode(p, forKey: .payload)
        case .cancelAck(let p): try c.encode(p, forKey: .payload)
        case .backupResult(let p): try c.encode(p, forKey: .payload)
        case .error(let p): try c.encode(p, forKey: .payload)
        case .response(_, let payload), .event(_, let payload): try c.encode(payload, forKey: .payload)
        }
    }
}

// MARK: - JSON coders

public enum WireJSON {
    public static func encoder() -> JSONEncoder {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        encoder.dateEncodingStrategy = .custom { date, enc in
            var c = enc.singleValueContainer()
            try c.encode(formatDate(date))
        }
        return encoder
    }

    public static func decoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom { dec in
            let c = try dec.singleValueContainer()
            let text = try c.decode(String.self)
            guard let date = parseDate(text) else {
                throw DecodingError.dataCorruptedError(in: c, debugDescription: "invalid timestamp \(text)")
            }
            return date
        }
        return decoder
    }

    /// RFC 3339 UTC with microseconds, e.g. `2026-12-18T09:30:15.123456Z`.
    public static func formatDate(_ date: Date) -> String {
        let seconds = date.timeIntervalSince1970
        var whole = floor(seconds)
        var micros = Int(((seconds - whole) * 1_000_000).rounded())
        if micros == 1_000_000 {
            whole += 1
            micros = 0
        }
        let base = Date(timeIntervalSince1970: whole).formatted(
            Date.ISO8601FormatStyle(timeZone: TimeZone(identifier: "UTC")!).year().month().day()
                .dateSeparator(.dash).time(includingFractionalSeconds: false).timeSeparator(.colon)
        )
        // Same form as the core's Timestamp::to_wire: no fraction when it is zero, else microseconds.
        return micros == 0 ? "\(base)Z" : "\(base).\(String(format: "%06d", micros))Z"
    }

    /// Parses RFC 3339 timestamps with an explicit offset and 0–9 fractional digits.
    /// Timestamps without a timezone are rejected (mirrors the server's AwareDatetime).
    public static func parseDate(_ text: String) -> Date? {
        let pattern = #"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?(Z|[+-]\d{2}:\d{2})$"#
        guard let regex = try? NSRegularExpression(pattern: pattern),
              let match = regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)),
              let baseRange = Range(match.range(at: 1), in: text),
              let zoneRange = Range(match.range(at: 3), in: text)
        else { return nil }
        let zone = String(text[zoneRange])
        guard let base = ISO8601DateFormatter().date(from: String(text[baseRange]) + zone) else { return nil }
        var fraction = 0.0
        if let fracRange = Range(match.range(at: 2), in: text) {
            fraction = Double("0." + text[fracRange]) ?? 0
        }
        return base.addingTimeInterval(fraction)
    }
}
