import Foundation
import LAICoreClient

extension AppState {
    // MARK: Account Hub

    /// How long one `accounts.complete_link` waits before the app asks again.
    static let linkPollMs = 60_000

    public func refreshAccounts() async {
        do {
            accounts = try await connection.call(Phase6Requests.AccountsList.self)
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Link a Google account: the core builds the PKCE consent URL, the browser opens it, and the
    /// app waits (in rounds) for Google's redirect to the core's 127.0.0.1 listener.
    public func linkGoogleAccount() {
        guard linkTask == nil else { return }
        linkTask = Task { [weak self] in
            await self?.runLink()
            self?.linkTask = nil
        }
    }

    public func cancelLink() {
        linkTask?.cancel()
        linkTask = nil
        pendingLink = nil
    }

    public var linking: Bool { linkTask != nil }

    func runLink() async {
        guard let started = await run({ [connection] in
            try await connection.call(Phase6Requests.AccountsBeginLink.self, AccountsBeginLinkPayload())
        }) else { return }
        guard isAllowedAuthorizationURL(started.authorizationURL), let url = URL(string: started.authorizationURL) else {
            lastError = "The core sent an unexpected sign-in address; nothing was opened."
            return
        }
        pendingLink = started
        defer { pendingLink = nil }
        openURL(url)
        while !Task.isCancelled && Date() < started.expiresAt {
            do {
                _ = try await connection.call(Phase6Requests.AccountsCompleteLink.self,
                                              AccountsCompleteLinkPayload(linkID: started.linkID),
                                              timeoutMs: Self.linkPollMs + 5_000)
                await refreshAccounts()
                return
            } catch CoreClientError.remote(let payload) where payload.code == .timeout {
                continue // the browser has not come back yet
            } catch CoreClientError.timedOut {
                continue
            } catch {
                if !Task.isCancelled { lastError = Self.describe(error) }
                await refreshAccounts()
                return
            }
        }
    }

    @discardableResult
    public func unlinkAccount(_ id: UUID) async -> AccountsUnlinkedPayload? {
        let result = await run { [connection] in
            try await connection.call(Phase6Requests.AccountsUnlink.self, AccountRefPayload(accountID: id))
        }
        await refreshAccounts()
        await refreshGrants()
        return result
    }

    @discardableResult
    public func refreshAccountToken(_ id: UUID) async -> AccountInfo? {
        let result = await run { [connection] in
            try await connection.call(Phase6Requests.AccountsRefresh.self, AccountRefPayload(accountID: id))
        }
        await refreshAccounts()
        return result?.account
    }

    /// Read-only on: new links ask for read scopes only and writes are refused. Off: links ask
    /// for send / event scopes (an account linked read-only must be linked again).
    @discardableResult
    public func setAccountsReadOnly(_ readOnly: Bool) async -> Bool {
        let ok = await updateSettings(["accounts.read_only": .bool(readOnly)])
        await refreshAccounts()
        return ok
    }
}
