import Foundation

// Tools in chat — Swift mirror of the web search payloads in `lai-contracts` (`ipc_payloads.rs`;
// see schemas/ipc/v1): `web.status`, `web.set_key`.

public enum ToolsRequests {
    public enum WebStatus: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = WebStatusPayload
        public static let type = "web.status"; public static let responseType = "web.status_result"
    }
    public enum WebSetKey: CoreRequest {
        public typealias Payload = WebSetKeyPayload; public typealias Response = WebStatusPayload
        public static let type = "web.set_key"; public static let responseType = "web.status_result"
    }

    public static let all: [any CoreRequest.Type] = [WebStatus.self, WebSetKey.self]
}

/// Save (or with `key` nil remove) the Brave Search API key; it goes to the Keychain only.
public struct WebSetKeyPayload: WirePayload {
    public var provider: String
    public var key: String?
    public init(key: String?) {
        self.provider = "brave"
        self.key = key
    }
    enum CodingKeys: String, CodingKey, CaseIterable { case provider, key }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(provider, forKey: .provider)
        try c.encode(key, forKey: .key)
    }
}

public struct WebStatusPayload: WirePayload {
    public var enabled: Bool
    /// `wikipedia`, `brave` or `searxng`.
    public var provider: String
    public var braveKeySaved: Bool
    public var searxngURL: String?
    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled, provider, braveKeySaved = "brave_key_saved", searxngURL = "searxng_url"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
