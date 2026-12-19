import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

/// Records what would have been posted to macOS.
@MainActor
final class RecordingNotifier: UserNotifier {
    var posted: [UIPushNotification] = []
    func post(_ notification: UIPushNotification) { posted.append(notification) }
}

// Phase 4 through the app layer against the real core: the push channel (subscribe on connect,
// live ui.notification events, macOS notifications gated by ui.show_notifications, ack), and the
// browser status / close-session calls. Nothing is mocked but the macOS notification center.

@Suite("Phase 4 UI against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core binary or engines .venv not found"))
@MainActor
struct Phase4EndToEndTests {
    @Test func taskUpdatesArePushedPostedAndAcknowledged() async throws {
        try await withHarness { h in
            let state = h.app()
            let notifier = RecordingNotifier()
            state.notifier = notifier
            state.start()
            try await waitFor("connection", timeout: 60) { state.phase.isConnected && !state.models.isEmpty }
            var params = Harness.small
            params.contextLength = 4096
            params.maxTokens = 48
            _ = await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: params)

            let started = try #require(await state.runAgent(goal: "2+2는?", tools: ["calculator"], maxSteps: 2,
                                                            inCurrentSession: false), "\(state.lastError ?? "")")
            try await waitFor("task notification", timeout: 120) {
                state.notifications.contains { $0.kind == .taskUpdate && $0.taskID == started.id }
            }
            let note = try #require(state.notifications.first { $0.taskID == started.id })
            #expect(note.title == "Task finished" || note.title == "Task failed")
            #expect(note.showSystemNotification)
            #expect(notifier.posted.map(\.seq).contains(note.seq))

            // acknowledged: a UI that connects now gets no replay of it
            let client = try await state.connection.connectedClient()
            let replay = try await client.call(Phase4Requests.UISubscribe.self, UISubscribePayload(afterSeq: 0))
            try await waitFor("ack") {
                let again = try? await client.call(Phase4Requests.UISubscribe.self, UISubscribePayload(afterSeq: 0))
                return again?.notifications.contains { $0.seq == note.seq } == false
            }
            #expect(replay.disconnectGraceSeconds == 15)

            // the same notification delivered twice (live and replayed) is handled once
            let before = (state.notifications.count, notifier.posted.count)
            await state.handle(note)
            #expect((state.notifications.count, notifier.posted.count) == before)

            // with ui.show_notifications off, the core says so and nothing is posted to macOS
            #expect(await state.updateSettings(["ui.show_notifications": .bool(false)]))
            let posted = notifier.posted.count
            let second = try #require(await state.runAgent(goal: "3+3는?", tools: ["calculator"], maxSteps: 2,
                                                           inCurrentSession: false))
            try await waitFor("second task notification", timeout: 120) {
                state.notifications.contains { $0.taskID == second.id && $0.kind == .taskUpdate }
            }
            #expect(state.notifications.last { $0.taskID == second.id }?.showSystemNotification == false)
            #expect(notifier.posted.count == posted)
        }
    }

    @Test func browserStatusIsSeparateFromTheModelBudget() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.refreshBrowser()
            let status = try #require(state.browser, "\(state.lastError ?? "")")
            #expect(status.enabled && status.sessions.isEmpty && status.workerPID == nil)
            #expect(status.memory.countsTowardModelBudget == false)
            #expect(status.memory.limitBytes == 2048 * 1024 * 1024)
            // closing a session that does not exist is not an error: nothing was closed
            await state.closeBrowserSession(UUID())
            #expect(state.lastError == nil, "\(state.lastError ?? "")")
            #expect(await state.updateSettings(["browser.allowed_origins": .array([.string("example.com")])]))
            #expect(!(await state.updateSettings(["browser.allowed_origins": .array([.string("file:///etc")])])))
            #expect(state.lastError != nil)
            state.clearError()
        }
    }
}

@Suite("Push notification handling")
@MainActor
struct PushHandlingTests {
    @Test func expiredNotificationsAreNotPosted() async throws {
        let state = AppState(connection: CoreConnection(paths: CorePaths(baseDir: URL(fileURLWithPath: "/nonexistent")),
                                                        options: .init(autoLaunch: false)))
        let notifier = RecordingNotifier()
        state.notifier = notifier
        await state.handle(UIPushNotification(seq: 1, kind: .approvalRequired, title: "Approval needed", body: "x",
                                              approvalID: UUID(), confirm: true))
        await state.handle(UIPushNotification(seq: 2, kind: .system, title: "Old", body: "y",
                                              expiresAt: Date().addingTimeInterval(-1)))
        await state.handle(UIPushNotification(seq: 3, kind: .system, title: "Quiet", body: "z",
                                              showSystemNotification: false))
        #expect(state.notifications.map(\.seq) == [1, 2, 3])
        #expect(notifier.posted.map(\.seq) == [1])
        state.clearError()
    }
}
