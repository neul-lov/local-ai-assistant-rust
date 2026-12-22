import Foundation

// Website sign-ins — Swift mirror of the `logins.*` payloads in `lai-contracts` (see
// schemas/ipc/v1). The password only ever travels app → core → Keychain; nothing sends it back.

public enum LoginsRequests {
    public enum List: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.list"; public static let responseType = "logins.list_result"
    }
    public enum Save: CoreRequest {
        public typealias Payload = LoginsSavePayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.save"; public static let responseType = "logins.list_result"
    }
    public enum Delete: CoreRequest {
        public typealias Payload = LoginRefPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.delete"; public static let responseType = "logins.list_result"
    }
    public enum SignIn: CoreRequest {
        public typealias Payload = LoginRefPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.sign_in"; public static let responseType = "logins.list_result"
    }
    public enum Answer: CoreRequest {
        public typealias Payload = LoginsAnswerPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.answer"; public static let responseType = "logins.list_result"
    }
    public enum Finish: CoreRequest {
        public typealias Payload = LoginsFinishPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.finish"; public static let responseType = "logins.list_result"
    }
    public enum SignOut: CoreRequest {
        public typealias Payload = LoginRefPayload; public typealias Response = LoginsListResultPayload
        public static let type = "logins.sign_out"; public static let responseType = "logins.list_result"
    }

    public static let all: [any CoreRequest.Type] = [
        List.self, Save.self, Delete.self, SignIn.self, Answer.self, Finish.self, SignOut.self,
    ]
}

public struct LoginsSavePayload: WirePayload {
    /// nil: a new sign-in.
    public var id: UUID?
    public var name: String
    public var loginURL: String
    public var username: String
    /// nil keeps the saved password.
    public var password: String?
    public var agentAccess: Bool
    public init(id: UUID?, name: String, loginURL: String, username: String, password: String?, agentAccess: Bool) {
        self.id = id
        self.name = name
        self.loginURL = loginURL
        self.username = username
        self.password = password
        self.agentAccess = agentAccess
    }
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, name, loginURL = "login_url", username, password, agentAccess = "agent_access"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct LoginRefPayload: WirePayload {
    public var id: UUID
    public init(id: UUID) { self.id = id }
    enum CodingKeys: String, CodingKey, CaseIterable { case id }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

/// For the page an automatic sign-in waits at. The code is never stored.
public enum SignInAnswer: Sendable {
    case code(String), choice(String), showWindow
}

public struct LoginsAnswerPayload: WirePayload {
    public var code: String?
    public var choice: String?
    public var showWindow = false
    public init(_ answer: SignInAnswer) {
        switch answer {
        case .code(let code): self.code = code
        case .choice(let choice): self.choice = choice
        case .showWindow: showWindow = true
        }
    }
    enum CodingKeys: String, CodingKey, CaseIterable { case code, choice, showWindow = "show_window" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct LoginsFinishPayload: WirePayload {
    /// true: close the window and keep nothing.
    public var cancel: Bool
    public init(cancel: Bool) { self.cancel = cancel }
    enum CodingKeys: String, CodingKey, CaseIterable { case cancel }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct SiteLogin: WirePayload, Identifiable {
    public var id: UUID
    public var name: String
    public var loginURL: String
    public var origin: String
    public var username: String
    public var hasPassword: Bool
    public var agentAccess: Bool
    public var signedInAt: Date?
    public var lastUsedAt: Date?
    public var createdAt: Date
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, name, loginURL = "login_url", origin, username, hasPassword = "has_password"
        case agentAccess = "agent_access", signedInAt = "signed_in_at", lastUsedAt = "last_used_at"
        case createdAt = "created_at"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct LoginWindow: WirePayload {
    public var loginID: UUID
    public var pageOrigin: String?
    public var signInForm: Bool
    public var filledUsername: Bool
    public var filledPassword: Bool
    /// An automatic sign-in: `working`, `code`, `number`, `approve`, `choice`, `captcha` or
    /// `refused`; nil: the user signs in in the window.
    public var step: String?
    public var number: String?
    /// The site's own words.
    public var message: String?
    public var choices: [String]
    public var codeRefused: Bool
    public var hidden: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case loginID = "login_id", pageOrigin = "page_origin", signInForm = "sign_in_form"
        case filledUsername = "filled_username", filledPassword = "filled_password"
        case step, number, message, choices, codeRefused = "code_refused", hidden
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct LoginsListResultPayload: WirePayload {
    /// A Chromium that can show the sign-in window was found on this Mac.
    public var available: Bool
    public var logins: [SiteLogin]
    public var window: LoginWindow?
    public var note: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case available, logins, window, note }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
