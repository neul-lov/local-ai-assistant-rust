import Foundation
import LAICoreClient

/// The cloud providers the core knows; each has its own key in the Keychain.
public enum CloudProvider: String, CaseIterable, Sendable {
    case groq, openrouter, gemini, custom

    public var label: String {
        switch self {
        case .groq: "Groq"
        case .openrouter: "OpenRouter"
        case .gemini: "Google Gemini"
        case .custom: L("Another OpenAI-compatible server")
        }
    }

    /// Where the user makes a key (nil: their own server).
    public var keyPage: URL? {
        switch self {
        case .groq: URL(string: "https://console.groq.com/keys")
        case .openrouter: URL(string: "https://openrouter.ai/settings/keys")
        case .gemini: URL(string: "https://aistudio.google.com/apikey")
        case .custom: nil
        }
    }
}

extension RouteTier {
    /// Short name of where a reply comes from.
    public var label: String {
        switch self {
        case .cloudFree: L("Cloud")
        case .tinyLocal: L("Small local model")
        case .heavyLocal: L("Large local model")
        }
    }

    public var symbol: String {
        switch self {
        case .cloudFree: "cloud"
        case .tinyLocal: "bolt"
        case .heavyLocal: "desktopcomputer"
        }
    }
}

extension CloudFailure {
    /// Why the cloud did not answer.
    public var label: String {
        switch self {
        case .offline: L("the cloud model could not be reached")
        case .timeout: L("the cloud model took too long")
        case .rateLimited: L("the cloud model's free limit is used up")
        case .tooLarge: L("the message was too long for the cloud model's free plan")
        case .server: L("the cloud provider has a problem")
        case .auth: L("the cloud provider refused the API key")
        case .rejected: L("the cloud provider refused the request")
        case .badResponse: L("the cloud model's answer broke off")
        }
    }
}

extension AppState {
    // MARK: Hybrid model routing (`routing.status`, `routing.set_key`, `chat.presence`, `chat.set_local_only`)

    public var routingMode: RoutingMode {
        setting("routing.mode")?.stringValue.flatMap(RoutingMode.init(rawValue:)) ?? routing?.mode ?? .hybrid
    }

    public var cloudProvider: CloudProvider {
        setting("routing.cloud_provider")?.stringValue.flatMap(CloudProvider.init(rawValue:)) ?? .groq
    }

    /// Public messages can go to the cloud model.
    public var cloudUsable: Bool {
        guard let state = routing?.cloud.state else { return false }
        return state == .ready || state == .coolingDown
    }

    /// Some model can answer: one that is loaded, one the core loads when it is needed, or the cloud.
    /// (A private message still needs a local one; the core says so when there is none.)
    public var canAnswer: Bool {
        guard phase.isConnected, engineEnabled else { return false }
        switch modelStatus?.state {
        case .ready?, .generating?: return true
        default: return cloudUsable || routing?.workerModelID != nil
        }
    }

    public func refreshRouting() async {
        do {
            routing = try await connection.call(RoutingRequests.Status.self).status
        } catch ConnectionError.notConnected {
        } catch {
            report(error)
        }
    }

    /// Saves (nil: removes) the chosen provider's API key; the core keeps it in the Keychain only.
    @discardableResult
    public func setCloudKey(_ key: String?) async -> Bool {
        let provider = cloudProvider.rawValue
        let result = await run { [connection] in
            try await connection.call(RoutingRequests.SetKey.self, RoutingSetKeyPayload(provider: provider, key: key))
        }
        if let result { routing = result.status }
        return result != nil
    }

    /// The chat window opened (the core may warm the tiny model up) or closed (it frees it).
    public func setChatOpen(_ open: Bool) async {
        guard open != chatOpen else { return }
        chatOpen = open
        await tellPresence(open)
    }

    /// After a reconnect: a core that was started again does not know the chat is open.
    func tellPresence() async {
        if chatOpen { await tellPresence(true) }
    }

    private func tellPresence(_ open: Bool) async {
        // Only a hint: without it the tiny model leaves after its idle time.
        if let result = try? await connection.call(RoutingRequests.ChatPresence.self, ChatPresencePayload(open: open), timeoutMs: 5_000) {
            routing = result.status
        }
    }

    func note(_ session: ChatSessionInfo) {
        if session.localOnly { localOnlySessions.insert(session.id) }
    }

    /// The conversation in front never goes to a cloud model.
    public var chatIsLocalOnly: Bool {
        nextChatLocalOnly || sessionID.map { localOnlySessions.contains($0) } == true
    }

    /// Whether `keepChatLocal` can still be taken back: nothing was said yet.
    public var canUndoLocalOnly: Bool { nextChatLocalOnly && transcript.isEmpty }

    /// Keeps the conversation on this Mac from now on. In an empty chat the mark goes with the first
    /// message, and pressing again takes it back; afterwards there is no way back.
    public func keepChatLocal() async {
        if transcript.isEmpty, sessionID.map({ localOnlySessions.contains($0) }) != true {
            nextChatLocalOnly.toggle()
            return
        }
        guard let id = sessionID else {
            nextChatLocalOnly = true // the first reply of a new conversation is still being written
            return
        }
        let session = await run { [connection] in
            try await connection.call(RoutingRequests.ChatSetLocalOnly.self, ChatSessionRefPayload(sessionID: id)).session
        }
        if let session { note(session) }
    }
}
