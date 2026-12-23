import AppKit
import Foundation
import LAICoreClient
import Observation

/// One line of the chat transcript as the UI shows it.
public struct ChatLine: Identifiable, Equatable, Sendable {
    public enum Role: String, Sendable { case user, assistant, notice }
    public let id: UUID
    public var role: Role
    public var text: String
    public var streaming: Bool
    public var finishReason: FinishReason?
    public var completionTokens: Int?
    public var durationMs: Double?
    /// The agent task that ran tools (web search, apps, ...) for this reply; its steps are in `agentSteps`.
    public var toolTaskID: UUID?
    /// The model that wrote this reply (nil for replies loaded from the history).
    public var route: RouteTaken?
    /// With this message the conversation became one that stays on this Mac.
    public var keptLocal = false

    public init(
        id: UUID = UUID(), role: Role, text: String, streaming: Bool = false, finishReason: FinishReason? = nil,
        completionTokens: Int? = nil, durationMs: Double? = nil
    ) {
        self.id = id
        self.role = role
        self.text = text
        self.streaming = streaming
        self.finishReason = finishReason
        self.completionTokens = completionTokens
        self.durationMs = durationMs
    }
}

/// All UI state. Mutated only on the main actor; every core call runs through the
/// `CoreConnection` actor, so the UI never blocks on IPC.
@MainActor
@Observable
public final class AppState {
    public let connection: CoreConnection

    // connection
    public private(set) var phase: ConnectionPhase = .idle
    public internal(set) var lastError: String?

    // model runtime
    public private(set) var models: [ModelDescriptor] = []
    public private(set) var modelsDir: String?
    public private(set) var dashboard: DashboardSnapshotPayload?
    public private(set) var modelBusy = false

    // chat
    public private(set) var transcript: [ChatLine] = []
    public private(set) var sessionID: UUID?
    public private(set) var isGenerating = false
    private var generation: Task<Void, Never>?
    /// Identifies the stream that currently owns `isGenerating` / the transcript rows.
    private var generationToken: UUID?
    /// True while a new-session or memory-clear transition is in flight (blocks sends).
    private var isResettingConversation = false
    /// A "new chat" request is in flight (the button is disabled meanwhile).
    public private(set) var isStartingNewChat = false
    /// Bumped when the chat input should take keyboard focus (e.g. "new chat" on an empty chat).
    public private(set) var focusInputRequests = 0

    // settings, permissions, memory
    public private(set) var settings: [String: JSONValue] = [:]
    public private(set) var settingDefinitions: [String: SettingDescription] = [:]
    public private(set) var grants: [PermissionGrant] = []
    public private(set) var memoryStats: MemoryStats?

    // Phase 3: sessions, context, agent tasks, long-term memory (actions in AppState+Phase3.swift)
    public internal(set) var sessions: [ChatSessionInfo] = []
    public internal(set) var contextStatus: ContextStatus?
    public internal(set) var lastConsolidation: ConsolidationReport?
    public internal(set) var isConsolidating = false
    public internal(set) var agentTasks: [AgentTaskRecord] = []
    public internal(set) var agentTools: [ToolInfo] = []
    /// Live steps per task, as broadcast by the core (most recent last, capped per task).
    public internal(set) var agentSteps: [UUID: [AgentStepEventPayload]] = [:]
    public internal(set) var webStatus: WebStatusPayload?
    // Hybrid model routing (actions in AppState+Routing.swift)
    public internal(set) var routing: RoutingStatus?
    /// What happens before the first word of a reply appears.
    public internal(set) var replyWait: ReplyWait = .looking
    /// Conversations known to stay on this Mac.
    var localOnlySessions: Set<UUID> = []
    /// The next message starts a conversation that stays on this Mac.
    var nextChatLocalOnly = false
    /// The chat window is open (told to the core again after a reconnect).
    var chatOpen = false
    /// Website sign-ins (actions in AppState+Logins.swift).
    public internal(set) var logins: LoginsListResultPayload?
    /// The sign-in box a chat asked for (`connect_account`); shown in the chat.
    public var accountRequest: AccountRequest?
    /// The sign-in that box started, and when.
    public internal(set) var boxSignIn: UUID?
    public internal(set) var boxStartedAt = Date.distantFuture
    public internal(set) var agentDetail: AgentTaskDetail?
    public internal(set) var memoryHits: [MemoryHit] = []
    public internal(set) var memoryDetail: MemoryDetail?
    public internal(set) var lastExport: MemoryExportedPayload?
    var agentWatcher: Task<Void, Never>?

    // Phase 4: push channel and browser (actions in AppState+Phase4.swift)
    /// Notifications the core pushed, most recent last.
    public internal(set) var notifications: [UIPushNotification] = []
    public internal(set) var browser: BrowserStatus?
    // Phase 5: Screen Engine (actions in AppState+Phase5.swift)
    public internal(set) var screen: ScreenStatus?
    /// The last `screen.capture_now` result (shown in Settings so the user sees what the model sees).
    public internal(set) var lastScreenCapture: ScreenCapturedPayload?
    // Phase 6: Account Hub (actions in AppState+Phase6.swift)
    public internal(set) var accounts: AccountsListResultPayload?
    // Phase 7: Task Scheduler and Computer Control (actions in AppState+Phase7.swift)
    public internal(set) var schedulerTasks: [ScheduledTask] = []
    public internal(set) var schedulerKinds: [TaskKindInfo] = []
    public internal(set) var automationStatus: AutomationStatus?
    public internal(set) var automationAdapters: [AutomationAdapter] = []
    // Phase 8.5: Korean embeddings (actions in AppState+Phase85.swift)
    public internal(set) var embeddingsStatus: EmbeddingsStatus?
    /// A link waiting for the browser (consent page open).
    public internal(set) var pendingLink: AccountsLinkStartedPayload?
    var linkTask: Task<Void, Never>?
    /// Opens the consent page (the default browser; tests record the URL instead).
    public var openURL: @MainActor (URL) -> Void = { url in NSWorkspace.shared.open(url) }
    /// Posts macOS notifications; nil = none (tests, or no app bundle).
    public var notifier: UserNotifier?
    var handledNotificationSeqs: Set<Int> = []
    var uiWatcher: Task<Void, Never>?

    /// Dashboard refreshes every second while visible (or generating), every 5 s while the chat is
    /// open or the app is in front, and every 30 s when only the menu bar icon shows. (Approvals are
    /// pushed by the core and do not wait for this.)
    public var dashboardVisible = false
    private static let unseenPolls = 6
    private var phaseWatcher: Task<Void, Never>?
    private var poller: Task<Void, Never>?
    private var settingsListeners: [(String, JSONValue) -> Void] = []

    /// The appearance in effect (`ui.appearance`), applied to every window.
    public private(set) var appearance: AppearanceSetting = .stored()
    /// Chosen while the core was unreachable: sent to the core when it next reports its settings.
    private var appearanceUnsynced = false
    /// Where the choice is kept between launches (tests use their own suite).
    public var appearanceDefaults: UserDefaults = .standard

    public init(connection: CoreConnection) {
        self.connection = connection
    }

    public convenience init(paths: CorePaths = .resolve(), options: CoreConnection.Options = .init()) {
        self.init(connection: CoreConnection(paths: paths, options: options))
    }

    // MARK: lifecycle

    public func start() {
        guard phaseWatcher == nil else { return }
        startAgentWatcher()
        startUIWatcher()
        phaseWatcher = Task { [weak self, connection] in
            await connection.start()
            for await phase in await connection.phases() {
                guard let self else { return }
                await self.apply(phase)
            }
        }
        poller = Task { [weak self] in
            var unseen = 0 // looks skipped since somebody could last see the result
            while !Task.isCancelled {
                guard let self else { return }
                let seen = self.dashboardVisible || self.isGenerating || self.chatOpen || NSApplication.shared.isActive
                if self.phase.isConnected, seen || unseen % Self.unseenPolls == 0 {
                    await self.refreshDashboard()
                    if self.dashboardVisible { await self.refreshBrowser() }
                }
                unseen = seen ? 0 : unseen + 1
                let interval: Duration = (self.dashboardVisible || self.isGenerating) ? .seconds(1) : .seconds(5)
                // The tolerance lets macOS wake the Mac for several timers at once.
                try? await Task.sleep(for: interval, tolerance: interval / 5)
            }
        }
    }

    /// Quit: stop watching, close the connection, stop a core this app launched.
    public func shutdown(terminateLaunchedCore: Bool = true) async {
        phaseWatcher?.cancel()
        poller?.cancel()
        agentWatcher?.cancel()
        agentWatcher = nil
        uiWatcher?.cancel()
        uiWatcher = nil
        generationToken = nil
        generation?.cancel()
        generation = nil
        isGenerating = false
        await setChatOpen(false) // a core that keeps running frees the tiny model
        phaseWatcher = nil
        poller = nil
        await connection.stop(terminateLaunchedCore: terminateLaunchedCore)
        phase = .stopped
    }

    private func apply(_ new: ConnectionPhase) async {
        let wasConnected = phase.isConnected
        phase = new
        if new.isConnected && !wasConnected {
            await refreshAll()
        }
    }

    /// Calls `listener` whenever a setting changes (after load and after every update).
    public func onSettingChange(_ listener: @escaping (String, JSONValue) -> Void) {
        settingsListeners.append(listener)
        for (key, value) in settings { listener(key, value) }
    }

    // MARK: helpers

    func run<T: Sendable>(_ work: @Sendable () async throws -> T) async -> T? {
        do {
            let value = try await work()
            return value
        } catch {
            report(error)
            return nil
        }
    }

    public static func describe(_ error: Error) -> String {
        if case CoreClientError.remote(let payload) = error {
            return coreText(payload.message) + (payload.retryable ? " " + L("(try again)") : "")
        }
        return coreText(String(describing: error))
    }

    /// Shows an error, unless the request was only cancelled because its view closed.
    func report(_ error: Error) {
        if !Task.isCancelled { lastError = Self.describe(error) }
    }

    public func clearError() { lastError = nil }

    // MARK: refresh

    public func refreshAll() async {
        await refreshSettings()
        await refreshModels()
        await refreshDashboard()
        await tellPresence()
        await loadHistory()
        await refreshGrants()
        await refreshMemoryStats()
        await refreshSessions()
        await refreshContext()
        await refreshAgents()
        await refreshBrowser()
        await refreshScreen()
        await refreshAccounts()
        await refreshLogins()
        await refreshScheduler()
        await refreshAutomation()
    }

    public func refreshModels() async {
        guard let list = await run({ [connection] in try await connection.call(CoreRequests.ModelList.self, ModelListPayload()) }) else { return }
        models = list.models
        modelsDir = list.modelsDir
    }

    public func refreshDashboard() async {
        do {
            dashboard = try await connection.call(CoreRequests.DashboardSnapshot.self)
            if let status = dashboard?.routing { routing = status }
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            report(error)
        }
    }

    public func refreshSettings() async {
        guard let values = await run({ [connection] in try await connection.call(CoreRequests.SettingsGet.self, SettingsGetPayload()) }) else { return }
        applySettings(values)
    }

    private func applySettings(_ values: SettingsValuesPayload) {
        settings.merge(values.values) { _, new in new }
        for definition in values.definitions { settingDefinitions[definition.key] = definition }
        if let value = values.values[AppearanceSetting.defaultsKey] { coreAppearanceChanged(value) }
        for (key, value) in values.values { for listener in settingsListeners { listener(key, value) } }
    }

    public func refreshGrants() async {
        guard let result = await run({ [connection] in try await connection.call(CoreRequests.PermissionsList.self) }) else { return }
        grants = result.grants
    }

    public func refreshMemoryStats() async {
        guard let result = await run({ [connection] in try await connection.call(CoreRequests.MemoryStatsGet.self) }) else { return }
        memoryStats = result.stats
    }

    // MARK: model runtime

    public var modelStatus: ModelStatus? { dashboard?.model }

    public func inferenceParamsFromSettings() -> InferenceParams? {
        guard let t = settings["inference.temperature"]?.doubleValue,
              let p = settings["inference.top_p"]?.doubleValue,
              let k = settings["inference.top_k"]?.intValue,
              let ctx = settings["inference.context_length"]?.intValue,
              let max = settings["inference.max_response_length"]?.intValue
        else { return nil }
        return InferenceParams(temperature: t, topP: p, topK: k, contextLength: ctx, maxTokens: max)
    }

    /// Per-reply sampling overrides built from the current settings. Only context length still needs a
    /// model load/switch; temperature, top-p, top-k and max tokens apply to the next reply.
    public func samplingOverridesFromSettings() -> SamplingOverrides? {
        var overrides = SamplingOverrides()
        var hasValue = false
        if let temperature = settings["inference.temperature"]?.doubleValue {
            overrides.temperature = temperature
            hasValue = true
        }
        if let topP = settings["inference.top_p"]?.doubleValue {
            overrides.topP = topP
            hasValue = true
        }
        if let topK = settings["inference.top_k"]?.intValue {
            overrides.topK = topK
            hasValue = true
        }
        // The core reserves max_tokens inside the context limit, so only pass it when it fits in the
        // loaded model's context window (otherwise fall back to the parameters the model was loaded with).
        if let maxTokens = settings["inference.max_response_length"]?.intValue,
           let contextLength = modelStatus?.params?.contextLength, maxTokens < contextLength {
            overrides.maxTokens = maxTokens
            hasValue = true
        }
        return hasValue ? overrides : nil
    }

    /// Settings-derived sampling overlaid with any explicit per-request overrides.
    private func resolvedOverrides(_ explicit: SamplingOverrides?) -> SamplingOverrides? {
        guard let explicit else { return samplingOverridesFromSettings() }
        var merged = samplingOverridesFromSettings() ?? SamplingOverrides()
        if let temperature = explicit.temperature { merged.temperature = temperature }
        if let topP = explicit.topP { merged.topP = topP }
        if let topK = explicit.topK { merged.topK = topK }
        if let maxTokens = explicit.maxTokens { merged.maxTokens = maxTokens }
        return merged
    }

    public func estimate(modelID: String, params: InferenceParams?) async -> MemoryEstimate? {
        await run { [connection] in
            try await connection.call(CoreRequests.ModelEstimate.self, ModelRefPayload(modelID: modelID, params: params)).estimate
        }
    }

    /// Loads `modelID`, or switches to it when another model is loaded.
    @discardableResult
    public func activate(modelID: String, params: InferenceParams? = nil) async -> ModelStatus? {
        modelBusy = true
        defer { modelBusy = false }
        let payload = ModelRefPayload(modelID: modelID, params: params)
        let status = await run { [connection] in
            // Ask the core for the live model state instead of trusting the polled dashboard cache.
            let current = try await connection.call(CoreRequests.ModelGetStatus.self).status
            let loaded = current.model != nil && current.state != .unloaded
            do {
                return loaded
                    ? try await connection.call(CoreRequests.ModelSwitch.self, payload, timeoutMs: WireProtocol.maxTimeoutMs).status
                    : try await connection.call(CoreRequests.ModelLoad.self, payload, timeoutMs: WireProtocol.maxTimeoutMs).status
            } catch CoreClientError.remote(let remote) where remote.code == .conflict {
                // Another client may have loaded or unloaded a model in between; try the other call.
                return loaded
                    ? try await connection.call(CoreRequests.ModelLoad.self, payload, timeoutMs: WireProtocol.maxTimeoutMs).status
                    : try await connection.call(CoreRequests.ModelSwitch.self, payload, timeoutMs: WireProtocol.maxTimeoutMs).status
            }
        }
        await refreshDashboard()
        return status
    }

    @discardableResult
    public func unloadModel() async -> ModelStatus? {
        modelBusy = true
        defer { modelBusy = false }
        let status = await run { [connection] in try await connection.call(CoreRequests.ModelUnload.self, timeoutMs: 60_000).status }
        await refreshDashboard()
        return status
    }

    @discardableResult
    public func registerCustomModel(path: String) async -> ModelDescriptor? {
        // Paths outside the models folder wait for approval in the dashboard (up to the approval timeout).
        let model = await run { [connection] in
            try await connection.call(CoreRequests.ModelRegisterCustom.self, ModelRegisterCustomPayload(path: path), timeoutMs: WireProtocol.maxTimeoutMs).model
        }
        await refreshModels()
        return model
    }

    public func unregisterCustomModel(id: String) async {
        _ = await run { [connection] in try await connection.call(CoreRequests.ModelUnregisterCustom.self, ModelUnregisterCustomPayload(modelID: id)) }
        await refreshModels()
    }

    // MARK: chat

    public func loadHistory() async {
        let requested = sessionID
        guard let history = await run({ [connection] in
            try await connection.call(CoreRequests.ChatHistory.self, ChatHistoryPayload(sessionID: requested, limit: 200))
        }) else { return }
        // `sessionID` is another one when the user already opened the next conversation.
        guard !isGenerating, !isResettingConversation, sessionID == requested else { return }
        sessionID = history.session?.id
        if let session = history.session { note(session) }
        transcript = history.messages.compactMap { record in
            switch record.role {
            case .user: ChatLine(role: .user, text: record.content)
            case .assistant: ChatLine(role: .assistant, text: record.content)
            case .system: nil
            }
        }
    }

    /// Starts a new conversation. When the current one is still empty there is nothing to start:
    /// the input just takes focus, so repeated presses never create empty conversations.
    public func newSession() async {
        guard !isStartingNewChat else { return }
        if transcript.isEmpty && !isGenerating {
            focusInputRequests += 1
            return
        }
        isStartingNewChat = true
        isResettingConversation = true
        defer {
            isResettingConversation = false
            isStartingNewChat = false
        }
        await stopGeneration()
        dropIdleSignInBox()
        guard let session = await run({ [connection] in try await connection.call(CoreRequests.ChatNewSession.self, ChatNewSessionPayload()).session }) else { return }
        sessionID = session.id
        note(session)
        nextChatLocalOnly = false
        transcript = []
        contextStatus = nil
        focusInputRequests += 1
        await refreshSessions()
    }

    /// The current conversation was erased: stop its reply and show an empty chat.
    func forgetCurrentSession() async {
        isResettingConversation = true
        defer { isResettingConversation = false }
        await stopGeneration()
        sessionID = nil
        nextChatLocalOnly = false
        transcript = []
        contextStatus = nil
    }

    /// Without this the next message would go to the newest conversation that is left.
    func startEmptySession() async {
        guard let session = await run({ [connection] in
            try await connection.call(CoreRequests.ChatNewSession.self, ChatNewSessionPayload()).session
        }) else { return }
        sessionID = session.id
        transcript = []
        contextStatus = nil
    }

    /// Shows another conversation (stopping a reply that is still streaming).
    public func switchSession(_ id: UUID) async {
        guard id != sessionID || transcript.isEmpty else { return }
        isResettingConversation = true
        await stopGeneration()
        dropIdleSignInBox()
        sessionID = id
        nextChatLocalOnly = false
        isResettingConversation = false
        await loadHistory()
        await refreshContext()
    }

    /// Sends `text` and streams the reply into the transcript. Returns when the reply is complete.
    public func send(_ text: String, overrides: SamplingOverrides? = nil) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isGenerating, !isResettingConversation else { return }
        let token = UUID()
        let effectiveOverrides = resolvedOverrides(overrides)
        isGenerating = true
        lastError = nil
        generationToken = token
        let task = Task { await self.stream(trimmed, overrides: effectiveOverrides, token: token) }
        generation = task
        await task.value
    }

    /// Starts sending without waiting (for the text field's submit action).
    public func submit(_ text: String) {
        Task { await send(text) }
    }

    public func cancelGeneration() {
        generation?.cancel()
    }

    /// Cancels any running reply and waits until its stream has stopped writing to this state.
    private func stopGeneration() async {
        generationToken = nil
        let task = generation
        generation = nil
        task?.cancel()
        await task?.value
        isGenerating = false
    }

    private func finishGeneration(_ token: UUID) {
        guard generationToken == token else { return }
        isGenerating = false
        generation = nil
        generationToken = nil
    }

    private func stream(_ text: String, overrides: SamplingOverrides?, token: UUID) async {
        defer { finishGeneration(token) }
        guard generationToken == token, !Task.isCancelled else { return }
        transcript.append(ChatLine(role: .user, text: text))
        let replyID = UUID()
        transcript.append(ChatLine(id: replyID, role: .assistant, text: "", streaming: true))
        let wasLocal = chatIsLocalOnly || nextChatLocalOnly
        replyWait = .looking
        let watcher = Task { [weak self] in await self?.watchReply(replyID) }
        defer { watcher.cancel() }
        let (deltas, sink) = AsyncStream<ChatDeltaPayload>.makeStream()
        let consumer = Task { @MainActor [weak self] in
            var next = 0
            var pending: [Int: String] = [:]
            for await delta in deltas {
                pending[delta.index] = delta.text
                while let piece = pending.removeValue(forKey: next) {
                    self?.appendToLine(replyID, piece)
                    next += 1
                }
            }
        }
        let (agentEvents, agentSink) = AsyncStream<AgentEvent>.makeStream()
        let agentConsumer = Task { @MainActor [weak self] in
            for await event in agentEvents {
                guard let self else { return }
                self.apply(event)
                if self.generationToken == token { self.openSignInBox(for: event) }
                if self.transcript.last(where: { $0.id == replyID })?.toolTaskID == nil {
                    self.updateLine(replyID) { $0.toolTaskID = event.taskID }
                }
            }
        }
        defer { agentSink.finish() }
        let localOnly = nextChatLocalOnly
        nextChatLocalOnly = false
        if localOnly, let id = sessionID { localOnlySessions.insert(id) }
        let payload = ChatSendPayload(sessionID: sessionID, text: text, overrides: overrides, localOnly: localOnly ? true : nil)
        do {
            let reply = try await connection.chat(payload, onAgent: { agentSink.yield($0) }) { sink.yield($0) }
            sink.finish()
            agentSink.finish()
            await consumer.value
            await agentConsumer.value
            // A newer session/clear (or a new reply) took ownership; leave its state alone.
            guard generationToken == token else { return }
            sessionID = reply.sessionID
            if localOnly { localOnlySessions.insert(reply.sessionID) }
            Task { [weak self] in
                await self?.refreshContext()
                // Its title and whether it stays on this Mac may have changed.
                await self?.refreshSessions()
                // A later message may have been the personal one: then the note is not this reply's.
                guard let self else { return }
                if !wasLocal, self.transcript.last?.id == replyID, self.localOnlySessions.contains(reply.sessionID) {
                    self.updateLine(replyID) { $0.keptLocal = true }
                }
                await self.showNewTitle(of: reply.sessionID)
            }
            updateLine(replyID) {
                $0.text = reply.text
                $0.streaming = false
                $0.finishReason = reply.finishReason
                $0.completionTokens = reply.completionTokens
                $0.durationMs = reply.durationMs
                if let task = reply.toolTaskID { $0.toolTaskID = task }
                $0.route = reply.route
            }
        } catch {
            sink.finish()
            agentSink.finish()
            await consumer.value
            await agentConsumer.value
            guard generationToken == token else { return }
            let cancelled = Task.isCancelled || (error as? CoreClientError).map {
                if case .remote(let p) = $0 { p.code == .cancelled } else { false }
            } == true
            updateLine(replyID) {
                $0.streaming = false
                if cancelled { $0.finishReason = .cancelled }
            }
            if !cancelled {
                report(error)
                transcript.append(ChatLine(role: .notice, text: Self.describe(error)))
            }
            if transcript.last(where: { $0.id == replyID })?.text.isEmpty == true && !cancelled {
                transcript.removeAll { $0.id == replyID }
            }
        }
    }

    private func appendToLine(_ id: UUID, _ piece: String) {
        updateLine(id) { $0.text += piece }
    }

    private func updateLine(_ id: UUID, _ change: (inout ChatLine) -> Void) {
        guard let index = transcript.firstIndex(where: { $0.id == id }) else { return }
        change(&transcript[index])
    }

    // MARK: settings

    public func setting(_ key: String) -> JSONValue? { settings[key] }

    // MARK: appearance

    /// Applies `choice` at once, keeps it locally and saves it in the core's settings. Works while
    /// the core is unreachable: the choice is then sent when the core reports its settings.
    public func setAppearance(_ choice: AppearanceSetting) async {
        adoptAppearance(choice)
        guard phase.isConnected else {
            appearanceUnsynced = true
            return
        }
        if await updateSettings([AppearanceSetting.defaultsKey: .string(choice.rawValue)]) {
            appearanceUnsynced = false
        } else {
            appearanceUnsynced = true
        }
    }

    /// The core's `ui.appearance` (after load and after every update).
    func coreAppearanceChanged(_ value: JSONValue) {
        let core = value.stringValue.flatMap(AppearanceSetting.init(rawValue:)) ?? .system
        if appearanceUnsynced, core != appearance {
            let local = appearance
            Task { await self.setAppearance(local) }
            return
        }
        appearanceUnsynced = false
        adoptAppearance(core)
    }

    private func adoptAppearance(_ choice: AppearanceSetting) {
        appearance = choice
        choice.store(in: appearanceDefaults)
        choice.apply()
    }

    @discardableResult
    public func updateSettings(_ values: [String: JSONValue]) async -> Bool {
        guard let result = await run({ [connection] in try await connection.call(CoreRequests.SettingsUpdate.self, SettingsUpdatePayload(values: values)) }) else {
            return false
        }
        applySettings(result)
        return true
    }

    // MARK: dashboard actions

    public func cancelTask(_ id: UUID) async {
        _ = await run { [connection] in try await connection.call(CoreRequests.TaskCancel.self, TaskCancelPayload(taskID: id)) }
        await refreshDashboard()
    }

    /// `confirm` must be true to allow an approval marked `confirm` (an action that cannot be undone);
    /// those are always allowed once.
    public func decide(_ approval: PendingApproval, allow: Bool, scope: GrantScope = .once, confirm: Bool = false) async {
        let scope = approval.confirm ? .once : scope
        _ = await run { [connection] in
            try await connection.call(CoreRequests.ApprovalDecide.self,
                                      ApprovalDecidePayload(approvalID: approval.id, allow: allow, scope: scope, confirm: confirm))
        }
        await refreshDashboard()
        await refreshGrants()
    }

    public func revoke(_ grant: PermissionGrant) async {
        _ = await run { [connection] in try await connection.call(CoreRequests.PermissionRevoke.self, PermissionRevokePayload(grantID: grant.id)) }
        await refreshGrants()
    }

    public func clearMemory() async {
        isResettingConversation = true
        defer { isResettingConversation = false }
        // Stop the running reply first so no late delta or completion can recreate the cleared session.
        await stopGeneration()
        guard let _ = await run({ [connection] in try await connection.call(CoreRequests.MemoryClear.self) }) else { return }
        transcript = []
        sessionID = nil
        nextChatLocalOnly = false
        contextStatus = nil
        agentSteps = [:]
        agentDetail = nil
        memoryHits = []
        memoryDetail = nil
        await refreshMemoryStats()
        await refreshSessions()
        await refreshAgents()
    }

    // MARK: power

    /// Forwarded from NSWorkspace sleep/wake notifications.
    @discardableResult
    public func power(_ event: PowerEvent) async -> PowerAckPayload? {
        let ack = await run { [connection] in try await connection.call(CoreRequests.Power.self, PowerPayload(event: event), timeoutMs: 10_000) }
        await refreshDashboard()
        return ack
    }
}
