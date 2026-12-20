import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 6 through the app layer against the real core. The full Google link (PKCE, loopback,
// Keychain through the helper, no token anywhere) is covered against a stand-in for Google in
// the Rust tests (`lai-core/tests/e2e_accounts.rs`); here: the app's side of the settings and the
// refusals a core without an OAuth client gives.

@Suite("Phase 6 account hub against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct Phase6EndToEndTests {
    @Test func settingsAndRefusalsWithoutAnOAuthClient() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            var opened: [URL] = []
            state.openURL = { opened.append($0) }

            await state.refreshAccounts()
            let list = try #require(state.accounts)
            #expect(list.accounts.isEmpty)
            #expect(list.configured == false)
            #expect(list.readOnly == true)

            // No client id: linking is refused before any browser page opens.
            state.linkGoogleAccount()
            try await waitFor("link attempt") { !state.linking }
            #expect(opened.isEmpty)
            #expect(state.lastError?.contains("google_client_id") == true, "\(state.lastError ?? "")")
            state.clearError()

            // Sending always asks: the switch cannot be turned off.
            #expect(await state.updateSettings(["accounts.require_send_approval": .bool(false)]) == false)
            state.clearError()
            await state.refreshSettings()
            #expect(state.setting("accounts.require_send_approval")?.boolValue == true)

            // Read-only can be switched both ways and the list reports it.
            #expect(await state.setAccountsReadOnly(false))
            #expect(state.accounts?.readOnly == false)
            #expect(await state.setAccountsReadOnly(true))
            #expect(state.accounts?.readOnly == true)

            // Unknown accounts.
            #expect(await state.unlinkAccount(UUID()) == nil)
            #expect(state.lastError != nil)
        }
    }
}

@Suite("Account Hub app helpers")
struct AccountHelperTests {
    @Test func onlyGoogleConsentPagesAreOpened() {
        #expect(isAllowedAuthorizationURL("https://accounts.google.com/o/oauth2/v2/auth?client_id=x"))
        #expect(isAllowedAuthorizationURL("http://127.0.0.1:5555/o/oauth2/v2/auth"))
        #expect(!isAllowedAuthorizationURL("https://accounts.google.com.evil.example/auth"))
        #expect(!isAllowedAuthorizationURL("http://accounts.google.com/auth"))
        #expect(!isAllowedAuthorizationURL("file:///etc/passwd"))
        #expect(!isAllowedAuthorizationURL("not a url"))
    }

    @Test func accountPayloadsDecodeWithoutTokens() throws {
        let json = """
        {"account": {"id": "0b6c1f9e-1c55-4b8e-9d55-3d1f8a2e7c10", "provider": "google", "email": "me@example.com",
         "display_name": null, "scopes": ["openid"], "status": "needs_relink", "can_write": false,
         "linked_at": "2026-12-18T09:30:14Z", "last_refreshed_at": null, "access_expires_at": null, "last_error": null}}
        """
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        let payload = try decoder.decode(AccountInfoPayload.self, from: Data(json.utf8))
        #expect(payload.account.status == .needsRelink)
        #expect(!AccountInfo.wireKeys.contains { $0.contains("token") })
    }
}
