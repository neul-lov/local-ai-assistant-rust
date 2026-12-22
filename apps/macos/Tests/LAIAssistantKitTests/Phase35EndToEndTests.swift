import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 3.5 through the app layer against the real core: agent tasks that outlive the request that
// started them (agent.started + broadcast events, seen by a second UI too), conversations and
// rename, the context gauge, and the long-term memory browser actions. Nothing is mocked.

@Suite("Phase 3 UI against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core binary or engines .venv not found"))
@MainActor
struct Phase35EndToEndTests {
    @Test func agentRunsDetachedAndStreamsToEveryClient() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let watcher = h.app(autoLaunch: false)  // a second UI attached to the same core
            watcher.start()
            try await waitFor("second UI") { watcher.phase.isConnected }
            var params = Harness.small
            params.contextLength = 4096
            params.maxTokens = 48
            _ = await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: params)
            #expect(state.modelStatus?.state == .ready, "\(state.lastError ?? "")")
            await state.refreshAgents()
            #expect(state.agentTools.contains { $0.name == "calculator" && !$0.irreversible })

            let clock = ContinuousClock()
            let began = clock.now
            let started = try #require(await state.runAgent(goal: "2+2는?", tools: ["calculator", "current_time"],
                                                            maxSteps: 3, inCurrentSession: false),
                                       "\(state.lastError ?? "")")
            #expect(clock.now - began < .seconds(5))  // agent.started comes back at once
            #expect(started.status == .queued)
            try await waitFor("task to finish", timeout: 120) {
                state.agentTasks.first { $0.id == started.id }?.status.isTerminal == true
            }
            let finished = try #require(state.agentTasks.first { $0.id == started.id })
            #expect(finished.status == .succeeded || finished.status == .failed)
            #expect(!(state.agentSteps[started.id] ?? []).isEmpty)
            #expect(state.agentSteps[started.id]?.first?.phase == .plan)
            // the other UI saw the same task and steps through the broadcast
            try await waitFor("broadcast to the second UI") {
                watcher.agentTasks.first { $0.id == started.id }?.status.isTerminal == true
            }
            #expect(!(watcher.agentSteps[started.id] ?? []).isEmpty)

            await state.loadAgentDetail(started.id)
            #expect(state.agentDetail?.task.id == started.id)
            #expect(state.agentDetail?.steps.isEmpty == false)
            // a finished task is not resumable; the core refuses and the UI shows why
            #expect(await state.resumeAgent(started.id) == nil)
            #expect(state.lastError != nil)
            state.clearError()
        }
    }

    @Test func sessionsRenameAndContextGauge() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            var params = Harness.small
            params.contextLength = 4096
            _ = await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: params)
            await state.send("안녕하세요")
            let first = try #require(state.sessionID)
            try await waitFor("session list") { state.sessions.contains { $0.id == first } }
            try await waitFor("context status") { state.contextStatus?.sessionID == first }
            let status = try #require(state.contextStatus)
            #expect(status.limitTokens == 4096 && status.usedTokens > 0)
            #expect(state.contextFill > 0 && state.contextFill < 1)

            let renamed = await state.renameSession(first, title: "  여행 계획 ")
            #expect(renamed?.title == "여행 계획")
            #expect(state.currentSession?.title == "여행 계획")

            await state.newSession()
            let second = try #require(state.sessionID)
            #expect(second != first && state.transcript.isEmpty)
            await state.switchSession(first)
            #expect(state.sessionID == first && state.transcript.count == 2)
            _ = await state.consolidateContext()  // a short chat may have nothing to retire
            #expect(state.lastError == nil, "\(state.lastError ?? "")")
            #expect(state.contextStatus?.sessionID == first)
        }
    }

    /// Regression: pressing "new chat" again and again must not pile up empty conversations.
    @Test func repeatedNewChatPressesMakeAtMostOneConversation() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            _ = await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: Harness.small)
            let db = h.paths.baseDir.appendingPathComponent("data/lai.sqlite3").path
            func rows() throws -> Int {
                let p = Process()
                p.executableURL = URL(fileURLWithPath: "/usr/bin/sqlite3")
                p.arguments = ["file:\(db)?mode=ro", "SELECT count(*) FROM memory_sessions"]
                let out = Pipe(); p.standardOutput = out
                try p.run(); p.waitUntilExit()
                let text = String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                return Int(text.trimmingCharacters(in: .whitespacesAndNewlines)) ?? -1
            }
            // Empty chat: presses only focus the input.
            let before = try rows()
            let focus = state.focusInputRequests
            for _ in 0..<5 { await state.newSession() }
            #expect(try rows() == before)
            #expect(state.focusInputRequests == focus + 5)

            await state.send("안녕하세요")
            let first = try #require(state.sessionID)
            let afterChat = try rows()
            // Rapid presses while the first request is in flight: one new conversation.
            let presses = (0..<6).map { _ in Task { await state.newSession() } }
            for press in presses { await press.value }
            let second = try #require(state.sessionID)
            #expect(second != first && state.transcript.isEmpty)
            #expect(try rows() == afterChat + 1)
            #expect(!state.isStartingNewChat)
            // And more presses on that empty one change nothing.
            for _ in 0..<3 { await state.newSession() }
            #expect(state.sessionID == second)
            #expect(try rows() == afterChat + 1)
            // The list shows the conversation with messages, not the empty one.
            await state.refreshSessions()
            #expect(state.sessions.map(\.id).contains(first))
            #expect(!state.sessions.map(\.id).contains(second))
            #expect(state.lastError == nil, "\(state.lastError ?? "")")
        }
    }

    @Test func memoryBrowserActions() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let written = try #require(await state.remember(content: "나는 플랫화이트를 좋아한다", predicate: "favorite_coffee",
                                                            object: "플랫화이트"))
            #expect(written.outcome == .created)
            let uid = try #require(written.memory?.uid)
            await state.searchMemories("플랫화이트")
            #expect(state.memoryHits.map(\.memory.uid) == [uid])
            #expect(state.memoryDetail?.memory.verification == .userStated)

            let updated = await state.updateMemory(uid, content: "나는 라떼를 좋아한다", object: "라떼")
            #expect(updated?.memory?.version == 2)
            #expect(state.memoryDetail?.versions.count == 2)
            #expect(state.memoryHits.first?.memory.content == "나는 라떼를 좋아한다")

            let retracted = await state.retractMemory(uid, reason: "더 이상 아님")
            #expect(retracted?.memory?.status == .retracted)
            await state.searchMemories("라떼")
            #expect(state.memoryHits.isEmpty)
            await state.searchMemories("라떼", statuses: MemoryStatus.allCases)
            #expect(state.memoryHits.map(\.memory.uid) == [uid])

            let exported = try #require(await state.exportMemories())
            #expect(exported.memories >= 1 && FileManager.default.fileExists(atPath: exported.directory))
            let report = await state.deleteMemory(target: .memory, id: uid.uuidString)
            #expect((report?.removed["memories"] ?? 0) >= 1, "\(state.lastError ?? "") \(String(describing: report))")
            #expect(state.memoryHits.isEmpty && state.memoryDetail == nil)
        }
    }
}
