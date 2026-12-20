import Foundation

// Phase 6 messages — Swift mirror of the Account Hub payloads in `lai-contracts`
// (`ipc_payloads.rs`, `components/accounts.rs`; see schemas/ipc/v1). No payload carries a token:
// tokens stay in the core's memory and the Keychain.

public enum Phase6Requests {
    public enum AccountsList: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = AccountsListResultPayload
        public static let type = "accounts.list"; public static let responseType = "accounts.list_result"
    }
    /// Starts a link: open `authorizationURL` in the browser, then call `AccountsCompleteLink`.
    public enum AccountsBeginLink: CoreRequest {
        public typealias Payload = AccountsBeginLinkPayload; public typealias Response = AccountsLinkStartedPayload
        public static let type = "accounts.begin_link"; public static let responseType = "accounts.link_started"
    }
    /// Waits (up to the request's timeout) for Google's redirect to 127.0.0.1; a timeout keeps the
    /// link so the app can call again.
    public enum AccountsCompleteLink: CoreRequest {
        public typealias Payload = AccountsCompleteLinkPayload; public typealias Response = AccountInfoPayload
        public static let type = "accounts.complete_link"; public static let responseType = "accounts.linked"
    }
    public enum AccountsUnlink: CoreRequest {
        public typealias Payload = AccountRefPayload; public typealias Response = AccountsUnlinkedPayload
        public static let type = "accounts.unlink"; public static let responseType = "accounts.unlinked"
    }
    public enum AccountsRefresh: CoreRequest {
        public typealias Payload = AccountRefPayload; public typealias Response = AccountInfoPayload
        public static let type = "accounts.refresh"; public static let responseType = "accounts.refreshed"
    }

    public static let all: [any CoreRequest.Type] = [
        AccountsList.self, AccountsBeginLink.self, AccountsCompleteLink.self, AccountsUnlink.self, AccountsRefresh.self,
    ]
}

public enum AccountProvider: String, Codable, Sendable { case google }
public enum AccountStatus: String, Codable, Sendable { case linked, needsRelink = "needs_relink" }

public struct AccountInfo: WirePayload, Identifiable {
    public var id: UUID
    public var provider: AccountProvider
    public var email: String
    public var displayName: String?
    public var scopes: [String]
    public var status: AccountStatus
    /// Linked with send / calendar-write scopes (still subject to read-only and a confirmed
    /// approval for every action).
    public var canWrite: Bool
    public var linkedAt: Date
    public var lastRefreshedAt: Date?
    /// When the access token in the core's memory expires (nil when none is held).
    public var accessExpiresAt: Date?
    public var lastError: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, provider, email, displayName = "display_name", scopes, status, canWrite = "can_write"
        case linkedAt = "linked_at", lastRefreshedAt = "last_refreshed_at", accessExpiresAt = "access_expires_at"
        case lastError = "last_error"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountsListResultPayload: WirePayload {
    public var accounts: [AccountInfo]
    /// An OAuth client id is configured in the core's config.toml (`[accounts] google_client_id`).
    public var configured: Bool
    public var readOnly: Bool
    enum CodingKeys: String, CodingKey, CaseIterable { case accounts, configured, readOnly = "read_only" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountsBeginLinkPayload: WirePayload {
    public var provider: AccountProvider
    public init(provider: AccountProvider = .google) { self.provider = provider }
    enum CodingKeys: String, CodingKey, CaseIterable { case provider }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountsLinkStartedPayload: WirePayload {
    public var linkID: UUID
    public var provider: AccountProvider
    public var authorizationURL: String
    public var redirectURI: String
    public var scopes: [String]
    public var expiresAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case linkID = "link_id", provider, authorizationURL = "authorization_url", redirectURI = "redirect_uri"
        case scopes, expiresAt = "expires_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountsCompleteLinkPayload: WirePayload {
    public var linkID: UUID
    public init(linkID: UUID) { self.linkID = linkID }
    enum CodingKeys: String, CodingKey, CaseIterable { case linkID = "link_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountInfoPayload: WirePayload {
    public var account: AccountInfo
    enum CodingKeys: String, CodingKey, CaseIterable { case account }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountRefPayload: WirePayload {
    public var accountID: UUID
    public init(accountID: UUID) { self.accountID = accountID }
    enum CodingKeys: String, CodingKey, CaseIterable { case accountID = "account_id" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct AccountsUnlinkedPayload: WirePayload {
    public var accountID: UUID
    public var removed: Bool
    public var revoked: Bool
    public var keychainItemsDeleted: Int
    public var grantsRevoked: Int
    enum CodingKeys: String, CodingKey, CaseIterable {
        case accountID = "account_id", removed, revoked, keychainItemsDeleted = "keychain_items_deleted"
        case grantsRevoked = "grants_revoked"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// The consent page must be Google's (or a local test endpoint); anything else is not opened.
public func isAllowedAuthorizationURL(_ text: String) -> Bool {
    guard let url = URL(string: text), let host = url.host?.lowercased() else { return false }
    if url.scheme == "https" { return host == "accounts.google.com" }
    return url.scheme == "http" && host == "127.0.0.1"
}
