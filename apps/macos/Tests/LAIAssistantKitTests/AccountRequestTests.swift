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

    @Test func theBoxFits() throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        for site in ["GitHub", "Google", "example"] {
            let host = NSHostingView(rootView: ConnectAccountView(state: state, request: AccountRequest(site: site)) {})
            #expect(host.fittingSize.width == 440)
            #expect(host.fittingSize.height > 150 && host.fittingSize.height < 500)
        }
    }
}
