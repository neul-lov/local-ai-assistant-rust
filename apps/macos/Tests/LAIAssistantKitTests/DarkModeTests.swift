import AppKit
import Foundation
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant
import LAICoreClient

/// WCAG contrast ratio of two colours (1…21).
@MainActor
func contrast(_ a: NSColor, _ b: NSColor, in appearance: NSAppearance.Name) -> Double {
    var ratio = 0.0
    NSAppearance(named: appearance)!.performAsCurrentDrawingAppearance {
        func lum(_ c: NSColor) -> Double {
            let c = c.usingColorSpace(.sRGB)!
            func ch(_ v: CGFloat) -> Double {
                let v = Double(v)
                return v <= 0.03928 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
            }
            return 0.2126 * ch(c.redComponent) + 0.7152 * ch(c.greenComponent) + 0.0722 * ch(c.blueComponent)
        }
        let (x, y) = (lum(a), lum(b))
        ratio = (max(x, y) + 0.05) / (min(x, y) + 0.05)
    }
    return ratio
}

@Suite("Dark mode")
@MainActor
struct DarkModeTests {
    private func defaults() -> UserDefaults {
        let name = "lai-tests-\(UUID().uuidString)"
        let d = UserDefaults(suiteName: name)!
        d.removePersistentDomain(forName: name)
        return d
    }

    @Test func choiceIsKeptAndAppliedWithoutTheCore() async {
        let d = defaults()
        #expect(AppearanceSetting.stored(in: d) == .system)
        let state = AppState(paths: CorePaths(baseDir: URL(fileURLWithPath: "/nonexistent-lai")), options: .init(autoLaunch: false))
        state.appearanceDefaults = d
        #expect(!state.phase.isConnected)

        await state.setAppearance(.dark)
        #expect(state.appearance == .dark)
        #expect(AppearanceSetting.stored(in: d) == .dark)
        #expect(NSApplication.shared.appearance?.name == .darkAqua)

        // Chosen offline: the core's older value does not override it (it is sent to the core instead).
        state.coreAppearanceChanged(.string("system"))
        #expect(state.appearance == .dark)

        await state.setAppearance(.light)
        #expect(NSApplication.shared.appearance?.name == .aqua)
        await state.setAppearance(.system)
        #expect(NSApplication.shared.appearance == nil)
        #expect(AppearanceSetting.stored(in: d) == .system)
        #expect(AppearanceSetting.allCases.map(\.label) == [L("System"), L("Light"), L("Dark")])
    }

    @Test func cautionColourReadsInBothAppearances() {
        for appearance in [NSAppearance.Name.aqua, .darkAqua] {
            let ratio = contrast(.caution, .windowBackgroundColor, in: appearance)
            #expect(ratio >= 3, "caution on the window background in \(appearance.rawValue): \(ratio)")
        }
        // What it replaces: plain yellow is unreadable on a light window.
        #expect(contrast(.systemYellow, .windowBackgroundColor, in: .aqua) < 2)
    }
}

/// Renders the main windows with live data in both appearances, checks that the dark one is dark
/// and the light one light, and (with LAI_RENDER_DIR set) writes PNGs to look at.
@Suite("Dark mode views against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct DarkModeRenderingTests {
    private func render<V: View>(_ view: V, size: NSSize, appearance: NSAppearance.Name, name: String) async -> NSBitmapImageRep? {
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: appearance)
        let host = NSHostingView(rootView: view.frame(width: size.width, height: size.height).background(Color(nsColor: .windowBackgroundColor)))
        host.frame = NSRect(origin: .zero, size: size)
        window.contentView = host
        try? await Task.sleep(for: .milliseconds(400))
        host.layoutSubtreeIfNeeded()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else { return nil }
        host.cacheDisplay(in: host.bounds, to: rep)
        if let dir = ProcessInfo.processInfo.environment["LAI_RENDER_DIR"], let png = rep.representation(using: .png, properties: [:]) {
            let suffix = appearance == .darkAqua ? "dark" : "light"
            try? png.write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name)-\(suffix).png"))
        }
        window.close()
        return rep
    }

    private func luminance(_ rep: NSBitmapImageRep) -> Double {
        var total = 0.0, count = 0.0
        for x in stride(from: 0, to: rep.pixelsWide, by: 6) {
            for y in stride(from: 0, to: rep.pixelsHigh, by: 6) {
                guard let c = rep.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) else { continue }
                total += 0.299 * c.redComponent + 0.587 * c.greenComponent + 0.114 * c.blueComponent
                count += 1
            }
        }
        return count > 0 ? total / count : 0
    }

    @Test func mainWindowsRenderInBothAppearancesAndTheSettingSyncs() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            state.appearanceDefaults = UserDefaults(suiteName: "lai-tests-\(UUID().uuidString)")!
            await state.activate(modelID: try h.modelID(state, "tiny.gguf"), params: Harness.small)
            await state.send("다크 모드 확인")
            await state.refreshDashboard()
            _ = await state.remember(content: "나는 어두운 화면을 좋아한다")
            await state.searchMemories("화면")
            await state.refreshAgents()
            await state.refreshEmbeddings()
            await state.refreshContext()

            let pending = PendingApproval(id: UUID(), capability: "tool.erase", requester: "agent", purpose: "Erase a note",
                                          createdAt: Date(), expiresAt: Date().addingTimeInterval(60),
                                          taskID: nil, goal: "정리해줘", preview: "erase_note({\"id\": 1})", confirm: true)
            let views: [(String, AnyView, NSSize)] = [
                ("chat", AnyView(ChatView(state: state, openDashboard: {}, openSettings: {})), NSSize(width: 400, height: 520)),
                ("dashboard", AnyView(DashboardView(state: state)), NSSize(width: 560, height: 680)),
                ("settings-appearance", AnyView(AppearanceTab(state: state)), NSSize(width: 620, height: 400)),
                ("settings-memory", AnyView(MemoryTab(state: state)), NSSize(width: 620, height: 520)),
                ("agents", AnyView(AgentView(state: state)), NSSize(width: 760, height: 560)),
                ("memory", AnyView(MemoryView(state: state)), NSSize(width: 780, height: 580)),
                ("approval", AnyView(ApprovalsCard(approvals: [pending]) { _, _, _, _ in }), NSSize(width: 520, height: 260)),
            ]
            for (name, view, size) in views {
                let light = try #require(await render(view, size: size, appearance: .aqua, name: name))
                let dark = try #require(await render(view, size: size, appearance: .darkAqua, name: name))
                #expect(luminance(light) > 0.55, "\(name) light: \(luminance(light))")
                #expect(luminance(dark) < 0.35, "\(name) dark: \(luminance(dark))")
            }

            // The choice reaches the core's settings and every window.
            await state.setAppearance(.dark)
            #expect(state.setting("ui.appearance")?.stringValue == "dark")
            #expect(NSApplication.shared.appearance?.name == .darkAqua)
            #expect(await state.updateSettings(["ui.appearance": .string("light")]))
            #expect(state.appearance == .light)
            #expect(NSApplication.shared.appearance?.name == .aqua)
            await state.setAppearance(.system)
            #expect(state.setting("ui.appearance")?.stringValue == "system")
            #expect(NSApplication.shared.appearance == nil)
        }
    }
}
