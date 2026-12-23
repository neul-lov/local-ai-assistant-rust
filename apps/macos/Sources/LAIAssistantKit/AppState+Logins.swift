import Foundation
import LAICoreClient

/// How hard the model works (`inference.effort`).
public enum EffortLevel: String, CaseIterable, Sendable {
    case veryLow = "very_low"
    case low, medium, high

    public var label: String {
        switch self {
        case .veryLow: L("Very low")
        case .low: L("Low")
        case .medium: L("Medium")
        case .high: L("High")
        }
    }

    public var symbol: String {
        switch self {
        case .veryLow: "moon.zzz"
        case .low: "tortoise"
        case .medium: "gauge.with.dots.needle.50percent"
        case .high: "hare"
        }
    }
}

extension AppState {
    public var effort: EffortLevel { setting("inference.effort")?.stringValue.flatMap(EffortLevel.init) ?? .veryLow }

    public func setEffort(_ level: EffortLevel) async {
        await updateSettings(["inference.effort": .string(level.rawValue)])
    }

    // MARK: Website sign-ins (`logins.*`)

    /// Also finishes a sign-in whose window the user closed; polled while a window is open.
    public func refreshLogins() async {
        do {
            adopt(try await connection.call(LoginsRequests.List.self))
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            report(error)
        }
    }

    /// Saves a sign-in. The password goes to the Keychain through the core and is not kept here.
    @discardableResult
    public func saveLogin(_ payload: LoginsSavePayload) async -> Bool {
        await login(LoginsRequests.Save.self, payload)
    }

    public func deleteLogin(_ id: UUID) async { await login(LoginsRequests.Delete.self, LoginRefPayload(id: id)) }

    /// Signs in with the saved user name and password in a minimized Chromium window; without a
    /// saved password the window is shown for the user to sign in.
    public func signIn(_ id: UUID) async { await login(LoginsRequests.SignIn.self, LoginRefPayload(id: id)) }

    /// The user's code or choice for the page a sign-in waits at.
    @discardableResult
    public func answerSignIn(_ answer: SignInAnswer) async -> Bool {
        await login(LoginsRequests.Answer.self, LoginsAnswerPayload(answer))
    }

    public func signOut(_ id: UUID) async { await login(LoginsRequests.SignOut.self, LoginRefPayload(id: id)) }

    /// Keeps the window's session (or with `cancel` closes it and keeps nothing).
    public func finishSignIn(cancel: Bool = false) async {
        await login(LoginsRequests.Finish.self, LoginsFinishPayload(cancel: cancel))
    }

    @discardableResult
    private func login<R: CoreRequest>(_ request: R.Type, _ payload: R.Payload) async -> Bool
        where R.Response == LoginsListResultPayload {
        let result = await run { [connection] in try await connection.call(request, payload, timeoutMs: 90_000) }
        if let result { adopt(result) }
        return result != nil
    }

    /// `connect_account` succeeded in this chat: show the sign-in box for the site it named.
    func openSignInBox(for event: AgentEvent) {
        guard case .step(let step) = event, step.phase == .execute, step.status == .completed,
              step.detail.tool == "connect_account" else { return }
        let arguments = agentSteps[step.taskID]?.first { $0.seq == step.seq }?.detail.arguments
        let request = AccountRequest(site: AccountRequest.site(in: arguments))
        // Asked again while that sign-in runs: it goes on.
        if boxSignIn != nil, logins?.window != nil, let accountRequest,
           accountRequest.site == request.site || (request.preset != nil && accountRequest.preset == request.preset) { return }
        Task { await closeSignInBox() }
        accountRequest = request
    }

    /// The sign-in ended without a session: the box shows its form again.
    public func boxSignInEnded() { boxSignIn = nil }

    public func dismissSignInBox() async {
        accountRequest = nil
        await closeSignInBox()
    }

    /// The box belongs to the conversation that asked for it, unless a sign-in is running in it.
    func dropIdleSignInBox() {
        guard logins?.window == nil else { return }
        accountRequest = nil
        boxSignIn = nil
    }

    /// The sign-in box was closed: a sign-in it started does not go on behind the user's back.
    func closeSignInBox() async {
        guard let id = boxSignIn else { return }
        boxSignIn = nil
        guard logins?.window?.loginID == id else { return }
        _ = try? await connection.call(LoginsRequests.Finish.self, LoginsFinishPayload(cancel: true))
        await refreshLogins()
    }

    /// Saves what the user typed in the sign-in box, then starts the sign-in.
    /// Returns the sign-in that is running, or nil (the reason is in `lastError`).
    public func connectAccount(_ payload: LoginsSavePayload) async -> UUID? {
        guard await saveLogin(payload),
              let login = logins?.logins.first(where: { $0.id == payload.id || (payload.id == nil && $0.name == payload.name) })
        else { return nil }
        boxStartedAt = Date()
        await signIn(login.id)
        guard logins?.window?.loginID == login.id else { return nil }
        boxSignIn = login.id
        return login.id
    }

    private func adopt(_ result: LoginsListResultPayload) {
        logins = result
        if let note = result.note { lastError = coreText(note) }
    }
}

public struct LoginPreset: Identifiable, Sendable, Equatable {
    public let name: String
    public let url: String
    /// Words that mean this site when the AI names one.
    let words: [String]
    public var id: String { name }

    public init(name: String, url: String, words: [String] = []) {
        self.name = name
        self.url = url
        self.words = words
    }

    public static let all = [
        LoginPreset(name: "GitHub", url: "https://github.com/login", words: ["github", "깃허브", "깃헙"]),
        LoginPreset(name: "Google (Gmail)", url: "https://accounts.google.com/ServiceLogin?continue=https://mail.google.com/mail/",
                    words: ["google", "gmail", "구글", "지메일"]),
        LoginPreset(name: "Naver", url: "https://nid.naver.com/nidlogin.login", words: ["naver", "네이버"]),
    ]
}

/// The site a chat wants to connect. The address always comes from this app or from the user, never
/// from the AI: a web page it read could otherwise lead the password to another site.
public struct AccountRequest: Identifiable, Sendable, Equatable {
    public let id = UUID()
    public let site: String

    public init(site: String) { self.site = site }

    /// Small models sometimes wrap the arguments in a copy of the whole call.
    static func site(in arguments: [String: JSONValue]?) -> String {
        if let site = arguments?["site"]?.stringValue { return site }
        if case .object(let inner)? = arguments?["arguments"] { return inner["site"]?.stringValue ?? "" }
        return ""
    }

    public var preset: LoginPreset? {
        let words = site.lowercased().split { !$0.isLetter && !$0.isNumber }
        return LoginPreset.all.first { preset in
            words.contains { word in preset.words.contains { word == $0 || (!$0.allSatisfy(\.isASCII) && word.hasPrefix($0)) } }
        }
    }

    /// The saved sign-in this is about, if there is one.
    public func existing(in logins: [SiteLogin]) -> SiteLogin? {
        if let preset, let host = URL(string: preset.url)?.host() {
            return logins.first { URL(string: $0.loginURL)?.host() == host }
        }
        return logins.first { $0.name.lowercased() == site.lowercased() }
    }
}
