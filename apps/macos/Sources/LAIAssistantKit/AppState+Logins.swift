import Foundation
import LAICoreClient

/// How hard the model works (`inference.effort`).
public enum EffortLevel: String, CaseIterable, Sendable {
    case low, medium, high

    public var label: String {
        switch self {
        case .low: L("Low effort")
        case .medium: L("Medium effort")
        case .high: L("High effort")
        }
    }

    public var symbol: String {
        switch self {
        case .low: "tortoise"
        case .medium: "gauge.with.dots.needle.50percent"
        case .high: "hare"
        }
    }
}

extension AppState {
    public var effort: EffortLevel { setting("inference.effort")?.stringValue.flatMap(EffortLevel.init) ?? .high }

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
            lastError = Self.describe(error)
        }
    }

    /// Saves a sign-in. The password goes to the Keychain through the core and is not kept here.
    @discardableResult
    public func saveLogin(_ payload: LoginsSavePayload) async -> Bool {
        await login(LoginsRequests.Save.self, payload)
    }

    public func deleteLogin(_ id: UUID) async { await login(LoginsRequests.Delete.self, LoginRefPayload(id: id)) }

    /// Opens the visible Chromium window at the site's sign-in page.
    public func signIn(_ id: UUID) async { await login(LoginsRequests.SignIn.self, LoginRefPayload(id: id)) }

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

    private func adopt(_ result: LoginsListResultPayload) {
        logins = result
        if let note = result.note { lastError = coreText(note) }
    }
}
