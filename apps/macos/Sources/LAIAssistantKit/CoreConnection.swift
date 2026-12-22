import Darwin
import Foundation
import LAICoreClient

/// Where the app is in reaching the Agent Core.
public enum ConnectionPhase: Equatable, Sendable {
    case idle
    case launching
    case connecting
    case connected(serverVersion: String)
    case reconnecting(attempt: Int, reason: String)
    case stopped

    public var isConnected: Bool { if case .connected = self { true } else { false } }

    public var label: String {
        switch self {
        case .idle: L("Not started")
        case .launching: L("Starting the core…")
        case .connecting: L("Connecting…")
        case .connected(let version): L("Connected (core \(version))")
        case .reconnecting(let attempt, let reason): L("Reconnecting (attempt \(attempt)): \(reason)")
        case .stopped: L("Stopped")
        }
    }
}

public enum ConnectionError: Error, Equatable, CustomStringConvertible {
    case notConnected
    case coreNotFound
    /// Packaged mode: the core's LaunchAgent waits for the user in Login Items.
    case agentNeedsApproval
    case agentNotFound

    public var description: String {
        switch self {
        case .notConnected: L("not connected to the core")
        case .agentNeedsApproval: L("allow LocalAIAssistant in System Settings › General › Login Items to start the core")
        case .agentNotFound: L("the core's LaunchAgent is missing from the app bundle; reinstall the app")
        case .coreNotFound: L("core not found; build it (`cd core && cargo build --release`), set LAI_CORE_BINARY or LAI_REPO_ROOT, or start `lai-core serve`")
        }
    }
}

/// Supervises the connection to the Agent Core.
///
/// * connects to a running core, or launches one (when allowed) if none answers,
/// * notices disconnects (core crash, restart, sleep) and reconnects with backoff,
/// * relaunches a core it launched itself if that process exits,
/// * keeps running regardless of which windows are open: the chat UI closing does not touch it.
public actor CoreConnection {
    public struct Options: Sendable {
        public var clientName: String
        public var clientVersion: String
        public var autoLaunch: Bool
        public var launchCommand: CoreLauncher.Command?
        public var connectTimeout: Double
        public var maxBackoff: Double
        /// Subscribe to the core's push channel (`ui.subscribe`) after every (re)connect.
        public var subscribeToUI: Bool
        /// Phase 9: who starts the core. `.launchAgent`: register the LaunchAgent and only
        /// connect (never launch or stop a process); `.appManaged`: launch it as before.
        public var launchMode: CoreLaunchMode

        public init(
            clientName: String = "LocalAIAssistant", clientVersion: String = "0.4.0", autoLaunch: Bool = true,
            launchCommand: CoreLauncher.Command? = nil, connectTimeout: Double = 30, maxBackoff: Double = 5,
            subscribeToUI: Bool = true, launchMode: CoreLaunchMode = .appManaged
        ) {
            self.launchMode = launchMode
            self.subscribeToUI = subscribeToUI
            self.clientName = clientName
            self.clientVersion = clientVersion
            self.autoLaunch = autoLaunch
            self.launchCommand = launchCommand
            self.connectTimeout = connectTimeout
            self.maxBackoff = maxBackoff
        }
    }

    public let paths: CorePaths
    private let options: Options
    private let launcher = CoreLauncher()
    private var client: CoreClient?
    private var supervisor: Task<Void, Never>?
    private var observers: [UUID: AsyncStream<ConnectionPhase>.Continuation] = [:]
    private var connectWaiters: [UUID: CheckedContinuation<CoreClient, Error>] = [:]
    private let agentHub = EventHub<AgentEvent>()
    private let uiHub = EventHub<UIPushNotification>()
    /// Highest push-notification seq seen: a reconnect replays only what came after it.
    private var uiLastSeq = 0
    public private(set) var phase: ConnectionPhase = .idle
    public private(set) var launchedCore = false
    public private(set) var connectCount = 0

    public init(paths: CorePaths, options: Options = Options()) {
        self.paths = paths
        self.options = options
    }

    // MARK: observation

    /// Phase changes, starting with the current phase.
    public func phases() -> AsyncStream<ConnectionPhase> {
        let (stream, continuation) = AsyncStream<ConnectionPhase>.makeStream(bufferingPolicy: .bufferingNewest(16))
        let id = UUID()
        observers[id] = continuation
        continuation.yield(phase)
        continuation.onTermination = { [weak self] _ in
            Task { await self?.removeObserver(id) }
        }
        return stream
    }

    private func removeObserver(_ id: UUID) { observers.removeValue(forKey: id) }

    /// Agent task progress (`agent.step`, `agent.task`) from the core, across reconnects. Tasks run
    /// in the core on their own: these events keep coming after the request that started them.
    public nonisolated func agentEvents() -> AsyncStream<AgentEvent> { agentHub.subscribe() }

    /// Notifications the core pushes (approval alerts, task updates, browser notices), across
    /// reconnects: live `ui.notification` events and, after each (re)connect, the outbox replay.
    /// A notification can arrive twice (live and replayed); consumers dedupe by `seq` and `ui.ack` it.
    public nonisolated func uiNotifications() -> AsyncStream<UIPushNotification> { uiHub.subscribe() }

    private func set(_ new: ConnectionPhase) {
        guard new != phase else { return }
        phase = new
        for continuation in observers.values { continuation.yield(new) }
    }

    // MARK: lifecycle

    public func start() {
        guard supervisor == nil else { return }
        supervisor = Task { await self.supervise() }
    }

    /// Stops supervising and closes the connection. A core this app launched is stopped
    /// gracefully only when `terminateLaunchedCore` is true.
    public func stop(terminateLaunchedCore: Bool) async {
        supervisor?.cancel()
        supervisor = nil
        client?.close()
        client = nil
        failWaiters(ConnectionError.notConnected)
        if terminateLaunchedCore, launchedCore {
            let launcher = self.launcher
            await Task.detached { launcher.terminate() }.value
            launchedCore = false
        }
        set(.stopped)
    }

    /// PID of a core this app launched (nil if it connected to an existing one).
    public var launchedCoreRunning: Bool { launcher.isRunning }

    private func supervise() async {
        var attempt = 0
        while !Task.isCancelled {
            do {
                let client = try await establish()
                attempt = 0
                connectCount += 1
                let hub = agentHub
                let ui = uiHub
                client.onBroadcastEvent { envelope in
                    // Delivered on the reader thread, in the order the core sent them.
                    if let event = AgentEvent(envelope) {
                        hub.publish(event)
                    } else if case .event(CoreEvents.uiNotification, let json) = envelope.body,
                              let payload = try? json.decode(UINotificationPayload.self) {
                        ui.publish(payload.notification)
                    }
                }
                self.client = client
                if options.subscribeToUI { await subscribeUI(client) }
                set(.connected(serverVersion: client.session.serverVersion))
                for waiter in connectWaiters.values { waiter.resume(returning: client) }
                connectWaiters.removeAll()
                let reason = await Self.waitForDisconnect(client)
                self.client = nil
                if Task.isCancelled { return }
                attempt += 1
                set(.reconnecting(attempt: attempt, reason: reason))
            } catch is CancellationError {
                return
            } catch {
                attempt += 1
                set(.reconnecting(attempt: attempt, reason: String(describing: error)))
            }
            let delay = min(options.maxBackoff, 0.2 * pow(2, Double(max(0, attempt - 1))))
            try? await Task.sleep(for: .seconds(delay))
        }
    }

    private func subscribeUI(_ client: CoreClient) async {
        do {
            let result = try await client.call(Phase4Requests.UISubscribe.self, UISubscribePayload(afterSeq: uiLastSeq),
                                               timeoutMs: 10_000)
            for notification in result.notifications { uiHub.publish(notification) }
            uiLastSeq = max(uiLastSeq, result.notifications.map(\.seq).max() ?? 0)
        } catch {
            // An older core without the push channel, or the connection dropped: the next connect retries.
        }
    }

    /// Records a notification as seen (from the live stream) so a reconnect does not replay it.
    public func noteUISeq(_ seq: Int) { uiLastSeq = max(uiLastSeq, seq) }

    private static func waitForDisconnect(_ client: CoreClient) async -> String {
        let (stream, continuation) = AsyncStream<String>.makeStream()
        client.onDisconnect { error in
            continuation.yield(String(describing: error))
            continuation.finish()
        }
        if !client.isConnected { return "connection closed" }
        var iterator = stream.makeAsyncIterator()
        return await iterator.next() ?? "connection closed"
    }

    private func establish() async throws -> CoreClient {
        do {
            return try await connectOnce()
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            // Nobody answered (or the handshake failed). Maybe launch a core below.
        }
        try Task.checkCancellation()
        if options.launchMode == .launchAgent { return try await establishThroughAgent() }
        // Nobody answered. Launch (or relaunch) a core if this app is allowed to.
        guard options.autoLaunch else { throw ConnectionError.notConnected }
        guard let command = options.launchCommand ?? CoreLauncher.locate(paths: paths) else {
            throw ConnectionError.coreNotFound
        }
        if !launcher.isRunning {
            set(.launching)
            try launcher.launch(command)
            launchedCore = true
        }
        let deadline = Date().addingTimeInterval(options.connectTimeout)
        var lastError: Error = ConnectionError.notConnected
        while Date() < deadline {
            try Task.checkCancellation()
            if !launcher.isRunning, let status = launcher.terminationStatus {
                throw CoreClientError.launchFailed("core exited with status \(status)")
            }
            do {
                return try await connectOnce()
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                lastError = error
            }
            try await Task.sleep(for: .milliseconds(100))
        }
        throw lastError
    }

    /// Packaged mode: make sure launchd runs the core (register the agent once), then wait for it.
    /// launchd restarts a crashed core by itself, so a disconnect only needs a reconnect.
    private func establishThroughAgent() async throws -> CoreClient {
        if options.autoLaunch {
            let state = try CoreAgent.register()
            switch state {
            case .requiresApproval: throw ConnectionError.agentNeedsApproval
            case .notFound: throw ConnectionError.agentNotFound
            case .enabled, .notRegistered: break
            }
        }
        set(.launching)
        let deadline = Date().addingTimeInterval(options.connectTimeout)
        var lastError: Error = ConnectionError.notConnected
        while Date() < deadline {
            try Task.checkCancellation()
            do {
                return try await connectOnce()
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                lastError = error
            }
            try await Task.sleep(for: .milliseconds(200))
        }
        throw lastError
    }

    private func connectOnce() async throws -> CoreClient {
        guard FileManager.default.fileExists(atPath: paths.tokenURL.path) else { throw ConnectionError.notConnected }
        if case .reconnecting = phase {} else if phase != .launching { set(.connecting) }
        return try await CoreClient.connect(
            paths: paths, clientName: options.clientName, clientVersion: options.clientVersion
        )
    }

    // MARK: requests

    /// The live client, waiting up to `timeout` seconds for a (re)connection.
    public func connectedClient(timeout: Double = 0) async throws -> CoreClient {
        if let client, client.isConnected { return client }
        guard timeout > 0, supervisor != nil else { throw ConnectionError.notConnected }
        return try await withThrowingTaskGroup(of: CoreClient.self) { group in
            group.addTask { try await self.waitForClient() }
            group.addTask {
                try await Task.sleep(for: .seconds(timeout))
                throw ConnectionError.notConnected
            }
            let client = try await group.next()!
            group.cancelAll()
            return client
        }
    }

    private func waitForClient() async throws -> CoreClient {
        if let client, client.isConnected { return client }
        let id = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                if Task.isCancelled {
                    continuation.resume(throwing: CancellationError())
                } else {
                    connectWaiters[id] = continuation
                }
            }
        } onCancel: {
            Task { await self.cancelWaiter(id) }
        }
    }

    private func cancelWaiter(_ id: UUID) {
        connectWaiters.removeValue(forKey: id)?.resume(throwing: CancellationError())
    }

    private func failWaiters(_ error: Error) {
        for waiter in connectWaiters.values { waiter.resume(throwing: error) }
        connectWaiters.removeAll()
    }

    public func call<R: CoreRequest>(
        _ kind: R.Type, _ payload: R.Payload, timeoutMs: Int? = nil, waitForConnection: Double = 0
    ) async throws -> R.Response {
        let client = try await connectedClient(timeout: waitForConnection)
        return try await client.call(kind, payload, timeoutMs: timeoutMs)
    }

    public func call<R: CoreRequest>(_ kind: R.Type, timeoutMs: Int? = nil) async throws -> R.Response
    where R.Payload == EmptyPayload {
        try await call(kind, EmptyPayload(), timeoutMs: timeoutMs)
    }

    public func chat(
        _ payload: ChatSendPayload, requestID: UUID = UUID(),
        onAgent: (@Sendable (AgentEvent) -> Void)? = nil,
        onDelta: @escaping @Sendable (ChatDeltaPayload) -> Void
    ) async throws -> ChatReplyPayload {
        let client = try await connectedClient()
        return try await client.chat(payload, requestID: requestID, onAgent: onAgent, onDelta: onDelta)
    }
}

/// Fans events out to subscribers, synchronously and in order.
final class EventHub<Event: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var observers: [UUID: AsyncStream<Event>.Continuation] = [:]

    func subscribe() -> AsyncStream<Event> {
        let (stream, continuation) = AsyncStream<Event>.makeStream(bufferingPolicy: .bufferingNewest(512))
        let id = UUID()
        lock.lock()
        observers[id] = continuation
        lock.unlock()
        continuation.onTermination = { [weak self] _ in
            guard let self else { return }
            self.lock.lock()
            self.observers.removeValue(forKey: id)
            self.lock.unlock()
        }
        return stream
    }

    func publish(_ event: Event) {
        lock.lock()
        let all = Array(observers.values)
        lock.unlock()
        for continuation in all { continuation.yield(event) }
    }
}
