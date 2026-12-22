import Darwin
import Foundation

/// Thread-safe registry of requests awaiting a response, keyed by request_id.
final class PendingResponses: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: [UUID: CheckedContinuation<ServerEnvelope, Error>] = [:]
    private var eventHandlers: [UUID: @Sendable (ServerEnvelope) -> Void] = [:]
    private var closedError: Error?
    private var broadcastHandler: (@Sendable (ServerEnvelope) -> Void)?

    func setBroadcastHandler(_ handler: (@Sendable (ServerEnvelope) -> Void)?) {
        lock.lock()
        broadcastHandler = handler
        lock.unlock()
    }

    func setEventHandler(_ id: UUID, _ handler: (@Sendable (ServerEnvelope) -> Void)?) {
        lock.lock()
        eventHandlers[id] = handler
        lock.unlock()
    }

    /// Routes a streamed event to the handler of its request. Events no request is waiting for
    /// (agent progress, which outlives the request that started it) go to the broadcast handler.
    func deliverEvent(_ envelope: ServerEnvelope) {
        lock.lock()
        let handler = waiting[envelope.requestID] != nil ? eventHandlers[envelope.requestID] : nil
        let broadcast = broadcastHandler
        lock.unlock()
        if let handler {
            handler(envelope)
        } else if case .event(let type, _) = envelope.body, type != CoreEvents.chatDelta {
            broadcast?(envelope)
        }
    }

    func register(_ id: UUID, _ continuation: CheckedContinuation<ServerEnvelope, Error>) {
        lock.lock()
        if let error = closedError {
            lock.unlock()
            continuation.resume(throwing: error)
            return
        }
        waiting[id] = continuation
        lock.unlock()
    }

    @discardableResult
    func resolve(_ envelope: ServerEnvelope) -> Bool {
        lock.lock()
        let continuation = waiting.removeValue(forKey: envelope.requestID)
        eventHandlers.removeValue(forKey: envelope.requestID)
        lock.unlock()
        continuation?.resume(returning: envelope)
        return continuation != nil
    }

    @discardableResult
    func fail(_ id: UUID, _ error: Error) -> Bool {
        lock.lock()
        let continuation = waiting.removeValue(forKey: id)
        eventHandlers.removeValue(forKey: id)
        lock.unlock()
        continuation?.resume(throwing: error)
        return continuation != nil
    }

    func failAll(_ error: Error) {
        lock.lock()
        closedError = error
        let all = waiting
        waiting.removeAll()
        eventHandlers.removeAll()
        lock.unlock()
        for continuation in all.values { continuation.resume(throwing: error) }
    }
}

/// Authenticated connection to the Agent Core.
///
/// * verifies the core runs as the current user (`getpeereid`) before sending the token,
/// * performs the `auth.hello` handshake with the per-launch token,
/// * multiplexes concurrent requests by `request_id`,
/// * maps Swift task cancellation to a `request.cancel` message,
/// * applies a local deadline (server timeout + grace) so a hung core never hangs the UI.
public final class CoreClient: @unchecked Sendable {
    public let session: AuthOkPayload
    private let socket: UnixSocket
    private let pending = PendingResponses()
    private let stateLock = NSLock()
    private var disconnectHandler: (@Sendable (Error) -> Void)?
    private var connected = true

    public static let localTimeoutGraceSeconds = 2.0

    private init(socket: UnixSocket, session: AuthOkPayload) {
        self.socket = socket
        self.session = session
    }

    public var isConnected: Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return connected
    }

    /// Receives agent events (`agent.step`, `agent.task`) that belong to no waiting request: every
    /// connected client gets them for as long as the task runs.
    public func onBroadcastEvent(_ handler: (@Sendable (ServerEnvelope) -> Void)?) {
        pending.setBroadcastHandler(handler)
    }

    public func onDisconnect(_ handler: @escaping @Sendable (Error) -> Void) {
        stateLock.lock()
        disconnectHandler = handler
        stateLock.unlock()
    }

    // MARK: connect

    public static func connect(
        paths: CorePaths,
        clientName: String = "LocalAIAssistant",
        clientVersion: String = "0.1.0",
        handshakeTimeout: Double = 5
    ) async throws -> CoreClient {
        try await runBlocking {
            let token = try TokenFile.read(at: paths.tokenURL)
            return try connectBlocking(
                socketPath: paths.socketURL.path, token: token, clientName: clientName,
                clientVersion: clientVersion, handshakeTimeout: handshakeTimeout
            )
        }
    }

    public static func connect(
        socketPath: String, token: String, clientName: String = "LocalAIAssistant",
        clientVersion: String = "0.1.0", handshakeTimeout: Double = 5
    ) async throws -> CoreClient {
        try await runBlocking {
            try connectBlocking(
                socketPath: socketPath, token: token, clientName: clientName,
                clientVersion: clientVersion, handshakeTimeout: handshakeTimeout
            )
        }
    }

    static func runBlocking<T: Sendable>(_ work: @escaping @Sendable () throws -> T) async throws -> T {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                continuation.resume(with: Result { try work() })
            }
        }
    }

    static func connectBlocking(
        socketPath: String, token: String, clientName: String, clientVersion: String, handshakeTimeout: Double
    ) throws -> CoreClient {
        let socket = try UnixSocket.connect(path: socketPath)
        do {
            try socket.verifyPeerIsCurrentUser()
            socket.setReceiveTimeout(seconds: handshakeTimeout)
            let hello = ClientEnvelope(
                timeoutMs: Int(handshakeTimeout * 1000),
                body: .authHello(AuthHelloPayload(token: token, clientName: clientName, clientVersion: clientVersion))
            )
            try socket.writeFrame(try WireJSON.encoder().encode(hello), maxBytes: WireProtocol.defaultMaxFrameBytes)
            let reply = try WireJSON.decoder().decode(
                ServerEnvelope.self, from: try socket.readFrame(maxBytes: WireProtocol.defaultMaxFrameBytes)
            )
            switch reply.body {
            case .authOk(let ok) where reply.requestID == hello.requestID:
                guard ok.protocolVersion == WireProtocol.version else {
                    throw CoreClientError.unsupportedProtocolVersion(ok.protocolVersion)
                }
                socket.setReceiveTimeout(seconds: nil)
                let client = CoreClient(socket: socket, session: ok)
                client.startReader()
                return client
            case .error(let payload):
                throw CoreClientError.remote(payload)
            default:
                throw CoreClientError.handshakeFailed("unexpected \(reply.body.type)")
            }
        } catch {
            socket.close()
            throw error
        }
    }

    // MARK: reader

    private func startReader() {
        let thread = Thread { [self] in readLoop() }
        thread.name = "lai-ipc-reader"
        thread.qualityOfService = .userInitiated
        thread.start()
    }

    private func readLoop() {
        let decoder = WireJSON.decoder()
        let maxBytes = session.maxFrameBytes
        while true {
            do {
                let frame = try socket.readFrame(maxBytes: maxBytes)
                let envelope = try decoder.decode(ServerEnvelope.self, from: frame)
                if envelope.body.isEvent {
                    pending.deliverEvent(envelope)
                } else {
                    pending.resolve(envelope)
                }
            } catch {
                let reason = (error as? CoreClientError) ?? .invalidMessage(String(describing: error))
                stateLock.lock()
                connected = false
                let handler = disconnectHandler
                stateLock.unlock()
                socket.close()
                pending.failAll(reason)
                handler?(reason)
                return
            }
        }
    }

    // MARK: requests

    /// Sends a request and awaits its response envelope (which may be an `error`).
    public func send(
        _ body: ClientBody, timeoutMs: Int? = nil, requestID: UUID = UUID(),
        onEvent: (@Sendable (ServerEnvelope) -> Void)? = nil
    ) async throws -> ServerEnvelope {
        let envelope = ClientEnvelope(requestID: requestID, timeoutMs: timeoutMs, body: body)
        let data = try WireJSON.encoder().encode(envelope)
        let localDeadline = Double(timeoutMs ?? session.defaultTimeoutMs) / 1000 + Self.localTimeoutGraceSeconds
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<ServerEnvelope, Error>) in
                pending.register(requestID, continuation)
                if let onEvent { pending.setEventHandler(requestID, onEvent) }
                do {
                    try socket.writeFrame(data, maxBytes: session.maxFrameBytes)
                } catch {
                    pending.fail(requestID, error)
                    return
                }
                DispatchQueue.global().asyncAfter(deadline: .now() + localDeadline) { [weak self] in
                    guard let self else { return }
                    if self.pending.fail(requestID, CoreClientError.timedOut(requestID)) {
                        self.sendCancelFrame(target: requestID)
                    }
                }
            }
        } onCancel: {
            self.sendCancelFrame(target: requestID)
        }
    }

    private func sendCancelFrame(target: UUID) {
        let cancel = ClientEnvelope(body: .cancel(CancelPayload(targetRequestID: target)))
        if let data = try? WireJSON.encoder().encode(cancel) {
            try? socket.writeFrame(data, maxBytes: session.maxFrameBytes)
        }
    }

    /// Sends a typed Phase 2 request and decodes its typed response. Remote errors throw `.remote`.
    public func call<R: CoreRequest>(
        _ kind: R.Type, _ payload: R.Payload, timeoutMs: Int? = nil, requestID: UUID = UUID(),
        onEvent: (@Sendable (ServerEnvelope) -> Void)? = nil
    ) async throws -> R.Response {
        // Long operations (model load, chat) ask for the most the server allows.
        let timeoutMs = timeoutMs.map { min($0, session.maxTimeoutMs) }
        let reply = try await send(.request(kind, payload), timeoutMs: timeoutMs, requestID: requestID, onEvent: onEvent)
        switch reply.body {
        case .response(let type, let json) where type == R.responseType:
            return try WireJSON.decoder().decode(Strict<R.Response>.self, from: try json.data()).value
        case .error(let payload): throw CoreClientError.remote(payload)
        default: throw CoreClientError.unexpectedResponse(reply.body.type)
        }
    }

    public func call<R: CoreRequest>(_ kind: R.Type, timeoutMs: Int? = nil) async throws -> R.Response
    where R.Payload == EmptyPayload {
        try await call(kind, EmptyPayload(), timeoutMs: timeoutMs)
    }

    /// Streams a chat reply: `onDelta` receives each piece of text as the model produces it.
    /// Cancelling the Swift task cancels the generation in the core (the partial reply is kept).
    public func chat(
        _ payload: ChatSendPayload, requestID: UUID = UUID(), timeoutMs: Int? = nil,
        onAgent: (@Sendable (AgentEvent) -> Void)? = nil,
        onDelta: @escaping @Sendable (ChatDeltaPayload) -> Void
    ) async throws -> ChatReplyPayload {
        try await call(CoreRequests.ChatSend.self, payload, timeoutMs: timeoutMs ?? session.maxTimeoutMs, requestID: requestID) { event in
            // Tools the reply uses run as an agent task whose steps arrive on this request.
            if let agent = AgentEvent(event) {
                onAgent?(agent)
                return
            }
            guard case .event(CoreEvents.chatDelta, let json) = event.body,
                  let delta = try? json.decode(ChatDeltaPayload.self) else { return }
            onDelta(delta)
        }
    }

    public func ping(nonce: String? = nil, timeoutMs: Int? = nil) async throws -> PongPayload {
        let reply = try await send(.ping(PingPayload(nonce: nonce)), timeoutMs: timeoutMs)
        switch reply.body {
        case .pong(let payload): return payload
        case .error(let payload): throw CoreClientError.remote(payload)
        default: throw CoreClientError.unexpectedResponse(reply.body.type)
        }
    }

    public func health(timeoutMs: Int? = nil) async throws -> HealthReportPayload {
        let reply = try await send(.health, timeoutMs: timeoutMs)
        switch reply.body {
        case .healthReport(let payload): return payload
        case .error(let payload): throw CoreClientError.remote(payload)
        default: throw CoreClientError.unexpectedResponse(reply.body.type)
        }
    }

    public func backup(timeoutMs: Int? = nil) async throws -> BackupResultPayload {
        let reply = try await send(.backup, timeoutMs: timeoutMs)
        switch reply.body {
        case .backupResult(let payload): return payload
        case .error(let payload): throw CoreClientError.remote(payload)
        default: throw CoreClientError.unexpectedResponse(reply.body.type)
        }
    }

    public func cancel(requestID: UUID) async throws -> CancelAckPayload {
        let reply = try await send(.cancel(CancelPayload(targetRequestID: requestID)))
        switch reply.body {
        case .cancelAck(let payload): return payload
        case .error(let payload): throw CoreClientError.remote(payload)
        default: throw CoreClientError.unexpectedResponse(reply.body.type)
        }
    }

    public func close() {
        socket.close()
    }
}
