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

    @Test func theBoxFits() throws {
        let state = AppState(options: CoreConnection.Options(autoLaunch: false))
        for site in ["GitHub", "Google", "example"] {
            let host = NSHostingView(rootView: ConnectAccountView(state: state, request: AccountRequest(site: site)) {})
            #expect(host.fittingSize.width == 440)
            #expect(host.fittingSize.height > 150 && host.fittingSize.height < 500)
        }
    }
}
