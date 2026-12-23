import AppKit
import Foundation
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant
import LAICoreClient

/// Renders the real SwiftUI views against a live core (model loaded, chat streamed, an approval
/// pending) in both appearances, and drives the window manager the hotkeys use.
@Suite("Views against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core binary or engines .venv not found"))
@MainActor
struct ViewRenderingTests {
    private func render<V: View>(_ view: V, size: NSSize, appearance: NSAppearance.Name) -> NSBitmapImageRep? {
        let host = NSHostingView(rootView: view)
        host.appearance = NSAppearance(named: appearance)
        host.frame = NSRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else { return nil }
        host.cacheDisplay(in: host.bounds, to: rep)
        return rep
    }

    /// Average luminance of the bitmap, to tell light from dark rendering.
    private func luminance(_ rep: NSBitmapImageRep) -> Double {
        var total = 0.0
        var count = 0.0
        for x in stride(from: 0, to: rep.pixelsWide, by: 8) {
            for y in stride(from: 0, to: rep.pixelsHigh, by: 8) {
                guard let c = rep.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) else { continue }
                total += 0.299 * c.redComponent + 0.587 * c.greenComponent + 0.114 * c.blueComponent
                count += 1
            }
        }
        return count > 0 ? total / count : 0
    }

    @Test func chatDashboardAndSettingsRenderLiveState() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: Harness.small)
            await state.send("Hello from the view test")
            await state.refreshDashboard()

            let chat = ChatView(state: state, openDashboard: {}, openSettings: {})
            let light = try #require(render(chat.background(Color(nsColor: .windowBackgroundColor)), size: NSSize(width: 400, height: 520), appearance: .aqua))
            let dark = try #require(render(chat.background(Color(nsColor: .windowBackgroundColor)), size: NSSize(width: 400, height: 520), appearance: .darkAqua))
            #expect(luminance(light) > 0.6)
            #expect(luminance(dark) < 0.4)

            let dashboard = DashboardView(state: state)
            #expect(render(dashboard, size: NSSize(width: 560, height: 680), appearance: .aqua) != nil)
            let settings = SettingsView(state: state)
            #expect(render(settings, size: NSSize(width: 620, height: 520), appearance: .darkAqua) != nil)

            // Phase 3 views with live data: a finished agent task with its steps, a memory, the gauge.
            await state.refreshAgents()
            let task = try #require(await state.runAgent(goal: "지금 몇 시야?", tools: ["current_time"], maxSteps: 2, inCurrentSession: false))
            try await waitFor("agent task", timeout: 120) { state.agentTasks.first { $0.id == task.id }?.status.isTerminal == true }
            await state.loadAgentDetail(task.id)
            #expect(render(AgentView(state: state), size: NSSize(width: 760, height: 560), appearance: .aqua) != nil)
            #expect(render(AgentTaskDetailView(state: state, task: try #require(state.agentTasks.first { $0.id == task.id })),
                           size: NSSize(width: 420, height: 520), appearance: .darkAqua) != nil)
            _ = await state.remember(content: "나는 녹차를 좋아한다")
            await state.searchMemories("녹차")
            let detail = try #require(state.memoryDetail)
            #expect(render(MemoryView(state: state), size: NSSize(width: 780, height: 580), appearance: .aqua) != nil)
            #expect(render(MemoryDetailView(state: state, detail: detail), size: NSSize(width: 420, height: 560), appearance: .darkAqua) != nil)
            await state.refreshContext()
            #expect(state.contextStatus != nil)
            #expect(render(ContextGauge(state: state), size: NSSize(width: 400, height: 30), appearance: .aqua) != nil)
            // An irreversible-action approval renders with only Deny / Allow once.
            let pending = PendingApproval(id: UUID(), capability: "tool.erase", requester: "agent", purpose: "Erase a note",
                                          createdAt: Date(), expiresAt: Date().addingTimeInterval(60),
                                          taskID: task.id, goal: "정리해줘", preview: "erase_note({\"id\": 1})", confirm: true)
            #expect(render(ApprovalsCard(approvals: [pending]) { _, _, _, _ in }, size: NSSize(width: 520, height: 260), appearance: .aqua) != nil)
        }
    }

    @Test func windowsOpenAndCloseWithoutTouchingTheCore() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.activate(modelID: try h.modelID(state, "tiny-mlx"), params: Harness.small)
            let pid = state.modelStatus?.workerPID
            let others = NSApp.windows // of tests that run at the same time
            let windows = WindowManager(state: state)

            windows.toggleChat()
            let panel = try #require(windows.panel)
            #expect(panel.isVisible)
            windows.showDashboard()
            windows.showSettings()
            #expect(NSApp.windows.contains { $0.title == L("Task Dashboard") && $0.isVisible })
            #expect(NSApp.windows.contains { $0.title == L("Settings") && $0.isVisible })
            windows.showAgents()
            windows.showMemory()
            #expect(NSApp.windows.contains { $0.title == L("Agent Tasks") && $0.isVisible })
            #expect(NSApp.windows.contains { $0.title == L("Long-term Memory") && $0.isVisible })

            // Close everything, as the user would.
            for window in NSApp.windows where window.isVisible && !others.contains(window) { window.close() }
            #expect(!panel.isVisible)
            try await Task.sleep(for: .milliseconds(300))

            // Background services keep running: same connection, same engine, still answering.
            #expect(state.phase.isConnected)
            await state.refreshDashboard()
            #expect(state.modelStatus?.state == .ready)
            #expect(state.modelStatus?.workerPID == pid)
            await state.send("Still here after closing the windows?")
            #expect(state.transcript.last?.role == .assistant && state.transcript.last?.text.isEmpty == false)

            // Reopening reuses the same panel.
            windows.toggleChat()
            #expect(panel.isVisible)
            panel.close()
        }
    }
}
