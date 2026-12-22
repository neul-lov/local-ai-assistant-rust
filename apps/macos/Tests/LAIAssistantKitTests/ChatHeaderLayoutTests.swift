import AppKit
import Foundation
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant
import LAICoreClient

/// The chat header stays one line at every popover/panel width, with a long model name, in both
/// appearances (it used to wrap the memory figure over several lines). With LAI_RENDER_DIR set,
/// writes PNGs to look at.
@Suite("Chat header layout against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct ChatHeaderLayoutTests {
    static let longName = "Qwen3.5-9B-Instruct-Korean-Long-Context (Q5_K_M)"

    private func render<V: View>(_ view: V, width: CGFloat, appearance: NSAppearance.Name, name: String) async -> CGFloat {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: 200), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: appearance)
        let host = NSHostingView(rootView: view.frame(width: width).fixedSize(horizontal: false, vertical: true)
            .background(Color(nsColor: .windowBackgroundColor)))
        window.contentView = host
        try? await Task.sleep(for: .milliseconds(300))
        let height = host.fittingSize.height
        host.frame = NSRect(x: 0, y: 0, width: width, height: height)
        host.layoutSubtreeIfNeeded()
        if let dir = ProcessInfo.processInfo.environment["LAI_RENDER_DIR"],
           let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: rep)
            let suffix = appearance == .darkAqua ? "dark" : "light"
            try? rep.representation(using: .png, properties: [:])?
                .write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name)-\(Int(width))-\(suffix).png"))
        }
        window.close()
        return height
    }

    @Test func headerStaysOneLineWithALongModelName() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: Harness.small)
            await state.refreshDashboard()
            #expect(state.modelStatus?.model != nil, "\(state.lastError ?? "")")
            for width in [340.0, 400.0, 560.0] {
                for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                    for (name, title) in [("header", nil), ("header-long", Self.longName)] {
                        let height = await render(
                            ChatHeader(state: state, openDashboard: {}, openSettings: {}, titleOverride: title),
                            width: width, appearance: appearance, name: name
                        )
                        #expect(height < 44, "\(name) at \(width) pt is \(height) pt tall")
                    }
                }
            }
        }
    }
}
