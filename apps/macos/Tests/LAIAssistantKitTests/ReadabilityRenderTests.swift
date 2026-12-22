import AppKit
import Foundation
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant
import LAICoreClient

/// Renders the dashboard and a chat reply with its tool steps in both appearances. With
/// LAI_RENDER_DIR set, writes PNGs to compare before / after a visual change.
@Suite("Readability renders", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct ReadabilityRenderTests {
    @discardableResult
    static func render<V: View>(_ view: V, width: CGFloat, appearance: NSAppearance.Name, name: String) async -> CGSize {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: 400), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: appearance)
        let host = NSHostingView(rootView: view.frame(width: width).fixedSize(horizontal: false, vertical: true)
            .padding(8).background(Color(nsColor: .windowBackgroundColor)))
        window.contentView = host
        try? await Task.sleep(for: .milliseconds(400))
        let size = host.fittingSize
        host.frame = NSRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()
        if let dir = ProcessInfo.processInfo.environment["LAI_RENDER_DIR"],
           let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: rep)
            let suffix = appearance == .darkAqua ? "dark" : "light"
            try? rep.representation(using: .png, properties: [:])?
                .write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name)-\(suffix).png"))
        }
        window.close()
        return size
    }

    static func step(_ task: UUID, _ seq: Int, _ tool: String, _ status: String, _ args: [String: Any]? = nil, error: String? = nil) throws -> AgentStepEventPayload {
        var detail: [String: Any] = ["tool": tool]
        if let args { detail["arguments"] = args }
        if let error { detail["error"] = error; detail["error_code"] = "TOOL_FAILED" }
        let json: [String: Any] = ["task_id": task.uuidString.lowercased(), "seq": seq, "phase": "execute", "status": status, "detail": detail]
        return try JSONDecoder().decode(AgentStepEventPayload.self, from: JSONSerialization.data(withJSONObject: json))
    }

    @Test func dashboardRenders() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: Harness.small)
            await state.refreshDashboard()
            for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                let size = await Self.render(DashboardView(state: state).frame(height: 900), width: 560, appearance: appearance, name: "dashboard")
                #expect(size.height > 100)
            }
        }
    }

    @Test func chatToolStepsRender() async throws {
        try await withHarness { h in
            let state = h.app(autoLaunch: false)
            let task = UUID()
            state.agentSteps[task] = [
                try Self.step(task, 1, "web_search", "completed", ["query": "2026년 월드컵 개최국"]),
                try Self.step(task, 2, "web_read", "completed", ["url": "https://ko.wikipedia.org/wiki/2026년_FIFA_월드컵"]),
                try Self.step(task, 3, "list_apps", "failed", error: "the user did not approve list_apps"),
            ]
            var reply = ChatLine(role: .assistant, text: "2026년 FIFA 월드컵은 미국, 캐나다, 멕시코가 공동 개최합니다.\n\n출처/Sources:\n- 2026년 FIFA 월드컵 – 위키백과", completionTokens: 48, durationMs: 2100)
            reply.toolTaskID = task
            let user = ChatLine(role: .user, text: "2026년 월드컵 개최국을 찾아봐줘.")
            for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                let view = VStack(alignment: .leading, spacing: 10) {
                    ChatBubble(line: user)
                    ToolActivityView(state: state, line: reply)
                    ChatBubble(line: reply)
                }
                let size = await Self.render(view, width: 400, appearance: appearance, name: "chat-tools")
                #expect(size.height > 100)
            }
        }
    }
}
