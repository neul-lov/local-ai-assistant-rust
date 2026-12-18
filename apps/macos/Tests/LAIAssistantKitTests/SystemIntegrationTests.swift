import AppKit
import Carbon.HIToolbox
import Foundation
import Testing
@testable import LAIAssistantKit

@Suite("System integration")
@MainActor
struct SystemIntegrationTests {
    @Test func hotKeySpecsParseEverySettingValue() throws {
        let chat = try #require(HotKeySpec("control+option+space"))
        #expect(chat.keyCode == UInt32(kVK_Space))
        #expect(chat.modifiers == UInt32(controlKey) | UInt32(optionKey))
        #expect(chat.display == "⌃⌥Space")
        #expect(HotKeySpec("option+space")?.modifiers == UInt32(optionKey))
        #expect(HotKeySpec("command+shift+space")?.display == "⇧⌘Space")
        #expect(HotKeySpec("control+option+d")?.keyCode == UInt32(kVK_ANSI_D))
        #expect(HotKeySpec("command+shift+d")?.modifiers == UInt32(cmdKey) | UInt32(shiftKey))
        #expect(HotKeySpec("off") == nil)
        #expect(HotKeySpec("space") == nil)
        #expect(HotKeySpec("hyper+space") == nil)
    }

    @Test func hotKeysRegisterWithTheSystemAndDispatch() throws {
        let center = HotKeyCenter.shared
        var fired = 0
        // An unusual combination so it does not collide with anything the user has bound.
        let spec = try #require(HotKeySpec("command+shift+d"))
        let ok = center.register(id: 900, spec: spec) { fired += 1 }
        #expect(ok)
        #expect(center.registered(id: 900) == spec)
        center.trigger(id: 900)
        #expect(fired == 1)
        // Re-registering replaces; "off" removes.
        center.register(id: 900, spec: nil) { fired += 100 }
        #expect(center.registered(id: 900) == nil)
        center.trigger(id: 900)
        #expect(fired == 1)
    }

    @Test func powerMonitorForwardsSleepAndWake() async throws {
        let center = NotificationCenter()
        var events: [String] = []
        let monitor = PowerMonitor(center: center) { event in events.append(event.rawValue) }
        center.post(name: NSWorkspace.willSleepNotification, object: nil)
        center.post(name: NSWorkspace.didWakeNotification, object: nil)
        try await waitFor("events", timeout: 5) { events.count == 2 }
        #expect(events == ["sleep", "wake"])
        monitor.invalidate()
        center.post(name: NSWorkspace.willSleepNotification, object: nil)
        try await Task.sleep(for: .milliseconds(100))
        #expect(events.count == 2)
    }

    @Test func appearanceSettingMapsToAppKit() {
        #expect(AppearanceSetting.system.nsAppearance == nil)
        #expect(AppearanceSetting.light.nsAppearance?.name == .aqua)
        #expect(AppearanceSetting.dark.nsAppearance?.name == .darkAqua)
        #expect(AppearanceSetting(rawValue: "dark") == .dark)
    }

    @Test func connectionWithoutACoreReportsAndRetries() async throws {
        let dir = try makeShortTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let connection = CoreConnection(paths: .init(baseDir: dir), options: .init(autoLaunch: false, maxBackoff: 0.2))
        await connection.start()
        var seen: [ConnectionPhase] = []
        for await phase in await connection.phases() {
            seen.append(phase)
            if case .reconnecting(let attempt, _) = phase, attempt >= 2 { break }
        }
        #expect(seen.contains { if case .reconnecting = $0 { true } else { false } })
        await #expect(throws: ConnectionError.notConnected) {
            try await connection.connectedClient(timeout: 0.3)
        }
        await connection.stop(terminateLaunchedCore: true)
        #expect(await connection.phase == .stopped)
    }
}
