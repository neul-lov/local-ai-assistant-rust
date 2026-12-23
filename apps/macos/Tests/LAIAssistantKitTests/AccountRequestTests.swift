import AppKit
import Foundation
import LAICoreClient
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant

/// The sign-in box a chat opens with `connect_account`.
@Suite("Account request")
@MainActor
struct AccountRequestTests {
    private func step(_ status: String, tool: String = "connect_account", site: String? = nil) throws -> AgentEvent {
        let arguments = site.map { #"{"site": "\#($0)"}"# } ?? "null"
        let json = #"{"task_id": "\#(Self.task)", "seq": 2, "phase": "execute", "status": "\#(status)", "detail": {"thought": null, "action": null, "tool": "\#(tool)", "arguments": \#(arguments), "error_code": null, "error": null, "event_id": null, "untrusted": null, "continues": null, "reason": null}}"#
        return .step(try JSONDecoder().decode(AgentStepEventPayload.self, from: Data(json.utf8)))
    }
    private static let task = UUID()

    @Test func opensOnlyAfterTheCallSucceeded() throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        for event in [try step("started", site: "GitHub"), try step("failed")] {
            state.apply(event)
            state.openSignInBox(for: event)
            #expect(state.accountRequest == nil)
        }
        let done = try step("completed")
        state.apply(done)
        state.openSignInBox(for: done)
        #expect(state.accountRequest?.site == "GitHub")
        #expect(state.accountRequest?.preset?.url == "https://github.com/login")

        state.accountRequest = nil
        state.openSignInBox(for: try step("completed", tool: "open_app"))
        #expect(state.accountRequest == nil)
    }

    @Test func theAddressNeverComesFromTheAI() {
        #expect(AccountRequest(site: "깃허브 계정").preset?.name == "GitHub")
        #expect(AccountRequest(site: "구글").preset?.name == "Google (Gmail)")
        #expect(AccountRequest(site: "https://github.com/login").preset?.url == "https://github.com/login")
        #expect(AccountRequest(site: "github-login.example").preset?.url == "https://github.com/login")
        #expect(AccountRequest(site: "https://evil.example/login").preset == nil)
        #expect(AccountRequest.site(in: ["tool": .string("connect_account"), "arguments": .object(["site": .string("Naver")])]) == "Naver")
        #expect(AccountRequest.site(in: nil) == "")
    }

    @Test func everyStepIsShown() throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        let login = try JSONDecoder().decode(SiteLogin.self, from: Data(#"{"id": "\#(Self.task)", "name": "GitHub", "login_url": "https://github.com/login", "origin": "https://github.com", "username": "a", "has_password": true, "agent_access": true, "signed_in_at": null, "last_used_at": null, "created_at": 0}"#.utf8))
        for step in ["null", "\"working\"", "\"code\"", "\"number\"", "\"approve\"", "\"choice\"", "\"captcha\"", "\"refused\""] {
            let json = #"{"login_id": "\#(Self.task)", "page_origin": "https://github.com", "sign_in_form": false, "filled_username": true, "filled_password": true, "step": \#(step), "number": "42", "message": "Check your phone\nWe sent a request to your iPhone.", "choices": ["Try another way", "Use a recovery code"], "code_refused": true, "hidden": true}"#
            let window = try JSONDecoder().decode(LoginWindow.self, from: Data(json.utf8))
            let view = SignInProgressView(state: state, login: login, window: window).padding(20).frame(width: 440)
                .background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: view)
            #expect(host.fittingSize.height > 80 && host.fittingSize.height < 420, "\(step)")
            if let folder = ProcessInfo.processInfo.environment["LAI_TEST_PICTURES"] {
                host.frame = NSRect(origin: .zero, size: host.fittingSize)
                host.layoutSubtreeIfNeeded()
                let rep = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                host.cacheDisplay(in: host.bounds, to: rep)
                let name = step.replacingOccurrences(of: "\"", with: "")
                try rep.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: folder).appendingPathComponent("step-\(name).png"))
            }
        }
    }

    @Test func theBoxFitsInTheChat() throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        for site in ["GitHub", "Google", "example"] {
            let host = NSHostingView(rootView: ConnectAccountView(state: state, request: AccountRequest(site: site)).frame(width: 376))
            #expect(host.fittingSize.width == 376)
            #expect(host.fittingSize.height > 150 && host.fittingSize.height < 460)
        }
    }

    @Test func theBoxGoesWithItsConversationAndRepeatsKeepOneBox() async throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        let started = try step("started", site: "GitHub"), done = try step("completed")
        for event in [started, done] { state.apply(event); state.openSignInBox(for: event) }
        let first = try #require(state.accountRequest?.id)
        state.openSignInBox(for: done) // nothing runs yet: a fresh form
        #expect(state.accountRequest != nil && state.accountRequest?.id != first)
        await state.dismissSignInBox()
        #expect(state.accountRequest == nil && state.boxSignIn == nil)
    }

    /// A click on the icon used to hide a chat that was open behind another window, or to leave it there.
    @Test func aCoveredChatComesToTheFront() async throws {
        let windows = WindowManager(state: AppState(options: CoreConnection.Options(autoLaunch: false)))
        func inFront(_ wanted: Bool, _ window: NSWindow) async throws -> Bool {
            for _ in 0..<40 where WindowManager.isInFront(window) != wanted { try await Task.sleep(for: .milliseconds(50)) }
            return WindowManager.isInFront(window) == wanted
        }
        func above(_ window: NSWindow) -> String {
            let list = CGWindowListCopyWindowInfo([.optionOnScreenAboveWindow, .excludeDesktopElements], CGWindowID(window.windowNumber))
            let names = (list as? [[String: Any]] ?? []).filter { $0["kCGWindowLayer"] as? Int == 0 }
                .map { "\($0["kCGWindowOwnerName"] ?? "?") '\($0["kCGWindowName"] ?? "")'" }
            return "visible: \(window.isVisible), above it: \(names)"
        }
        windows.showChat(under: NSRect(x: 400, y: 800, width: 30, height: 24))
        let panel = try #require(windows.panel)
        // Tests that run at the same time open their windows in the middle.
        let corner = try #require(NSScreen.screens.first).visibleFrame.origin
        panel.contentViewController = nil
        panel.setFrame(NSRect(origin: corner, size: NSSize(width: 160, height: 120)), display: true)
        let cover = NSWindow(contentRect: panel.frame, styleMask: [.titled], backing: .buffered, defer: false)
        cover.isReleasedWhenClosed = false
        defer { cover.orderOut(nil); panel.orderOut(nil) }
        #expect(try await inFront(true, panel), "\(above(panel))")
        cover.orderFrontRegardless()
        #expect(try await inFront(false, panel))
        windows.toggleChat()
        #expect(try await inFront(true, panel), "\(above(panel))")
    }

    /// The menu bar popover used to close when Settings was used.
    @Test func theChatStaysOpenWhileOtherWindowsAreUsed() {
        let others = NSApp.windows // of tests that run at the same time
        let windows = WindowManager(state: AppState(options: CoreConnection.Options(autoLaunch: false)))
        windows.addStatusItem()
        #expect(windows.status?.button?.image != nil)
        // Not performClick: its tracking stops the test process's run loop.
        if let button = windows.status?.button { button.sendAction(button.action, to: button.target) }
        defer { if let item = windows.status { NSStatusBar.system.removeStatusItem(item) } }
        let panel = windows.panel
        #expect(panel?.isVisible == true && panel?.level == .normal && panel?.hidesOnDeactivate == false)
        windows.showSettings()
        NotificationCenter.default.post(name: NSApplication.didResignActiveNotification, object: NSApp)
        #expect(panel?.isVisible == true)
        for window in NSApp.windows where window.isVisible && !others.contains(window) { window.orderOut(nil) }
        windows.toggleChat()
        #expect(windows.panel === panel && panel?.level == .floating)
        panel?.orderOut(nil)
    }
}
