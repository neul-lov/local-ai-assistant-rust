import Foundation
import LAICoreClient

extension AppState {
    // MARK: AI engine power (`engine.enabled`)

    /// Off: the core unloads the model, stops the embedding worker, cancels agent tasks and pauses
    /// scheduled AI work; nothing loads a model again until it is turned back on. Kept across restarts.
    public var engineEnabled: Bool { setting("engine.enabled") != .bool(false) }

    public func setEngineEnabled(_ on: Bool) async {
        if !on, isGenerating { cancelGeneration() }
        await updateSettings(["engine.enabled": .bool(on)])
        await refreshDashboard()
        await refreshEmbeddings()
    }

    // MARK: Tools in chat

    public var chatToolsEnabled: Bool { setting("chat.tools_enabled") != .bool(false) }
    public var computerControlEnabled: Bool { setting("automation.ui_control_enabled") == .bool(true) }

    /// Steps of the tool task behind a chat reply, in order.
    public func toolSteps(for line: ChatLine) -> [AgentStepEventPayload] {
        guard let id = line.toolTaskID else { return [] }
        return (agentSteps[id] ?? []).sorted { $0.seq < $1.seq }
    }

    /// Approvals waiting for the tool task behind a chat reply.
    public func toolApprovals(for line: ChatLine) -> [PendingApproval] {
        guard let id = line.toolTaskID else { return [] }
        return dashboard?.approvals.filter { $0.taskID == id } ?? []
    }

    // MARK: Web search (`web.status`, `web.set_key`)

    public func refreshWebStatus() async {
        do {
            webStatus = try await connection.call(ToolsRequests.WebStatus.self)
        } catch ConnectionError.notConnected {
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Saves (nil: removes) the Brave Search API key; the core keeps it in the Keychain only.
    @discardableResult
    public func setBraveKey(_ key: String?) async -> Bool {
        let result = await run { [connection] in
            try await connection.call(ToolsRequests.WebSetKey.self, WebSetKeyPayload(key: key))
        }
        if let result { webStatus = result }
        return result != nil
    }
}
