import Foundation
import LAICoreClient

/// Phase 3 actions: conversations, context gauge, agent tasks and the long-term memory browser.
/// Every call goes through `CoreConnection`; the core validates everything again.
extension AppState {
    // MARK: sessions

    public func refreshSessions() async {
        guard let result = await run({ [connection] in
            try await connection.call(CoreRequests.ChatSessions.self, ChatSessionsPayload(limit: 100))
        }) else { return }
        sessions = result.sessions
        for session in result.sessions { note(session) }
    }

    /// Renames a conversation (an empty title clears it).
    @discardableResult
    public func renameSession(_ id: UUID, title: String) async -> ChatSessionInfo? {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let session = await run { [connection] in
            try await connection.call(CoreRequests.ChatRenameSession.self,
                                      ChatRenameSessionPayload(sessionID: id, title: trimmed.isEmpty ? nil : String(trimmed.prefix(200)))).session
        }
        await refreshSessions()
        return session
    }

    /// Permanently erases a conversation: its messages, its agent tasks and the memories that came
    /// only from it. The current one is replaced by an empty chat.
    @discardableResult
    public func deleteSession(_ id: UUID) async -> Bool {
        let current = id == sessionID
        guard await deleteMemory(target: .session, id: id.uuidString, reason: "deleted by the user") != nil else {
            if current { await switchSession(id) }
            return false
        }
        if current { await startEmptySession() }
        return true
    }

    /// Erases every conversation; long-term memories with another source stay.
    public func deleteAllSessions() async {
        await forgetCurrentSession()
        await refreshSessions()
        while let next = sessions.first {
            guard await deleteMemory(target: .session, id: next.id.uuidString, reason: "deleted by the user") != nil else { break }
            if sessions.contains(where: { $0.id == next.id }) { break } // no progress
        }
        await startEmptySession()
    }

    public var currentSession: ChatSessionInfo? { sessions.first { $0.id == sessionID } }

    // MARK: context

    public func refreshContext() async {
        guard sessionID != nil else { contextStatus = nil; return }
        do {
            contextStatus = try await connection.call(Phase3Requests.ContextStatusGet.self,
                                                      ContextRefPayload(sessionID: sessionID)).status
        } catch ConnectionError.notConnected {
        } catch CoreClientError.remote(let remote) where remote.code == .notFound || remote.code == .conflict {
            contextStatus = nil  // no model loaded yet, or the session is gone
        } catch {
            report(error)
        }
    }

    /// Consolidates the conversation now: old turns become a summary and long-term memories.
    @discardableResult
    public func consolidateContext() async -> ConsolidationReport? {
        guard sessionID != nil, !isConsolidating else { return nil }
        isConsolidating = true
        defer { isConsolidating = false }
        guard let result = await run({ [connection, sessionID] in
            try await connection.call(Phase3Requests.ContextConsolidate.self, ContextRefPayload(sessionID: sessionID),
                                      timeoutMs: WireProtocol.maxTimeoutMs)
        }) else { return nil }
        contextStatus = result.status
        lastConsolidation = result.report
        return result.report
    }

    /// Fraction of the context window in use (0...1), for the gauge.
    public var contextFill: Double {
        guard let status = contextStatus, status.limitTokens > 0 else { return 0 }
        return min(1, Double(status.usedTokens) / Double(status.limitTokens))
    }

    // MARK: agent tasks

    func startAgentWatcher() {
        guard agentWatcher == nil else { return }
        let events = connection.agentEvents()
        agentWatcher = Task { [weak self] in
            for await event in events {
                guard let self else { return }
                self.apply(event)
            }
        }
    }

    /// Applies a broadcast agent event (the tasks may have been started by another client).
    public func apply(_ event: AgentEvent) {
        switch event {
        case .step(let step):
            var steps = agentSteps[step.taskID] ?? []
            if let index = steps.firstIndex(where: { $0.seq == step.seq }) {
                var step = step // the last event of a call leaves its arguments out
                step.detail.arguments = step.detail.arguments ?? steps[index].detail.arguments
                steps[index] = step
            } else {
                steps.append(step)
            }
            agentSteps[step.taskID] = Array(steps.suffix(200))
        case .task(let task):
            upsert(task)
            if agentDetail?.task.id == task.id { agentDetail?.task = task }
            if task.status.isTerminal || task.status == .interrupted {
                Task { [weak self] in await self?.refreshDashboard() }
            }
        }
    }

    private func upsert(_ task: AgentTaskRecord) {
        if let index = agentTasks.firstIndex(where: { $0.id == task.id }) {
            agentTasks[index] = task
        } else {
            agentTasks.insert(task, at: 0)
        }
    }

    public func refreshAgents() async {
        guard let result = await run({ [connection] in
            try await connection.call(Phase3Requests.AgentList.self, AgentListPayload(limit: 100))
        }) else { return }
        agentTasks = result.tasks
        agentTools = result.tools
    }

    /// Starts an agent task. Returns at once (the core answers `agent.started`); progress arrives as
    /// events, and the task keeps running if this window closes.
    @discardableResult
    public func runAgent(goal: String, tools: [String]? = nil, maxSteps: Int? = nil,
                         inCurrentSession: Bool = true) async -> AgentTaskRecord? {
        let trimmed = goal.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let payload = AgentRunPayload(goal: String(trimmed.prefix(4000)), sessionID: inCurrentSession ? sessionID : nil,
                                      allowedTools: tools, maxSteps: maxSteps)
        guard let started = await run({ [connection] in
            try await connection.call(Phase3Requests.AgentRun.self, payload).task
        }) else { return nil }
        upsert(started)
        return started
    }

    @discardableResult
    public func resumeAgent(_ id: UUID) async -> AgentTaskRecord? {
        guard let started = await run({ [connection] in
            try await connection.call(Phase3Requests.AgentResume.self, AgentTaskRefPayload(taskID: id)).task
        }) else { return nil }
        upsert(started)
        return started
    }

    @discardableResult
    public func cancelAgent(_ id: UUID) async -> AgentTaskRecord? {
        guard let task = await run({ [connection] in
            try await connection.call(Phase3Requests.AgentCancel.self, AgentTaskRefPayload(taskID: id)).task
        }) else { return nil }
        upsert(task)
        return task
    }

    public func loadAgentDetail(_ id: UUID) async {
        guard let detail = await run({ [connection] in
            try await connection.call(Phase3Requests.AgentGet.self, AgentTaskRefPayload(taskID: id)).detail
        }) else { return }
        agentDetail = detail
        upsert(detail.task)
    }

    // MARK: long-term memory

    public func searchMemories(_ text: String, kinds: [MemoryKind]? = nil, statuses: [MemoryStatus] = [.active],
                               includeSensitive: Bool = false, limit: Int = 50) async {
        let query = MemoryQuery(text: text.trimmingCharacters(in: .whitespacesAndNewlines), kinds: kinds,
                                statuses: statuses.isEmpty ? [.active] : statuses,
                                includeSensitive: includeSensitive, limit: min(max(limit, 1), 100))
        guard let result = await run({ [connection] in
            try await connection.call(Phase3Requests.MemorySearch.self, MemorySearchPayload(query: query))
        }) else { return }
        memoryHits = result.hits
    }

    public func loadMemory(_ uid: UUID) async {
        guard let detail = await run({ [connection] in
            try await connection.call(Phase3Requests.MemoryGet.self, MemoryRefPayload(uid: uid)).detail
        }) else { return }
        memoryDetail = detail
    }

    /// Saves something the user states directly (verified as the user's own words by the core).
    @discardableResult
    public func remember(content: String, kind: MemoryKind = .semantic, predicate: String? = nil,
                         object: String? = nil, tags: [String] = [], importance: Double = 0.5) async -> MemoryWriteResult? {
        let text = content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return nil }
        let proposal = MemoryProposal(kind: kind, subject: "user", predicate: predicate.flatMap { $0.isEmpty ? nil : $0 },
                                      object: object.flatMap { $0.isEmpty ? nil : $0 }, content: text, tags: tags,
                                      importance: importance)
        let result = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryRemember.self, MemoryRememberPayload(proposal: proposal)).result
        }
        await afterMemoryWrite(result?.memory?.uid)
        return result
    }

    @discardableResult
    public func updateMemory(_ uid: UUID, content: String? = nil, object: String? = nil, importance: Double? = nil,
                             tags: [String]? = nil) async -> MemoryWriteResult? {
        let result = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryUpdate.self,
                                      MemoryUpdatePayload(uid: uid, content: content, object: object,
                                                          importance: importance, tags: tags)).result
        }
        await afterMemoryWrite(uid)
        return result
    }

    @discardableResult
    public func verifyMemory(_ uid: UUID) async -> MemoryWriteResult? {
        let result = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryVerify.self, MemoryRefPayload(uid: uid)).result
        }
        await afterMemoryWrite(uid)
        return result
    }

    @discardableResult
    public func retractMemory(_ uid: UUID, reason: String) async -> MemoryWriteResult? {
        let why = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        let result = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryRetract.self,
                                      MemoryRetractPayload(uid: uid, reason: why.isEmpty ? "retracted by the user" : why)).result
        }
        await afterMemoryWrite(uid)
        return result
    }

    /// Permanently erases a memory (or a session / task and everything derived from it).
    @discardableResult
    public func deleteMemory(target: MemoryDeletePayload.Target, id rawID: String, reason: String? = nil) async -> ErasureReport? {
        // The core stores ids in canonical lowercase form; Foundation's uuidString is uppercase.
        let id = UUID(uuidString: rawID).map { $0.uuidString.lowercased() } ?? rawID
        // Stop a reply still streaming into the conversation being erased, so nothing recreates it.
        if target == .session, let uid = UUID(uuidString: id), uid == sessionID {
            await forgetCurrentSession()
        }
        let report = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryDelete.self,
                                      MemoryDeletePayload(target: target, targetID: id, reason: reason)).report
        }
        if report != nil {
            if target == .memory, let uid = UUID(uuidString: id) {
                memoryHits.removeAll { $0.memory.uid == uid }
                if memoryDetail?.memory.uid == uid { memoryDetail = nil }
            }
            await refreshMemoryStats()
            await refreshSessions()
            await refreshAgents()
        }
        return report
    }

    /// Erases every long-term memory; conversations stay.
    public func deleteAllMemories() async {
        var gone: Set<UUID> = []
        while true {
            let query = MemoryQuery(text: "", kinds: nil, statuses: MemoryStatus.allCases, includeSensitive: true, limit: 100)
            guard let hits = await run({ [connection] in
                try await connection.call(Phase3Requests.MemorySearch.self, MemorySearchPayload(query: query)).hits
            }) else { break }
            let left = hits.map(\.memory.uid).filter { !gone.contains($0) }
            if left.isEmpty { break }
            for uid in left {
                gone.insert(uid)
                do {
                    _ = try await connection.call(Phase3Requests.MemoryDelete.self,
                                                  MemoryDeletePayload(target: .memory, targetID: uid.uuidString.lowercased(), reason: "deleted by the user"))
                } catch CoreClientError.remote(let remote) where remote.code == .notFound {
                    continue // went with a memory it was derived from
                } catch {
                    lastError = Self.describe(error)
                    await refreshMemoryStats()
                    return
                }
            }
        }
        memoryHits = []
        memoryDetail = nil
        await refreshMemoryStats()
    }

    @discardableResult
    public func exportMemories(includeArchive: Bool = true, includeSensitive: Bool = false) async -> MemoryExportedPayload? {
        let exported = await run { [connection] in
            try await connection.call(Phase3Requests.MemoryExport.self,
                                      MemoryExportPayload(includeArchive: includeArchive, includeSensitive: includeSensitive),
                                      timeoutMs: 120_000)
        }
        if let exported { lastExport = exported }
        return exported
    }

    private func afterMemoryWrite(_ uid: UUID?) async {
        if let uid { await loadMemory(uid) }
        if let index = memoryHits.firstIndex(where: { $0.memory.uid == uid }), let memory = memoryDetail?.memory {
            memoryHits[index].memory = memory
        }
        await refreshMemoryStats()
    }
}

extension AgentTaskStatus {
    public var isTerminal: Bool { self == .succeeded || self == .failed || self == .cancelled }
    public var isActive: Bool { self == .queued || self == .running || self == .waitingApproval }
}
