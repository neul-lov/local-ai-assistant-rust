import Foundation

// Phase 5 messages — Swift mirror of the Screen Engine payloads in `lai-contracts`
// (`ipc_payloads.rs`, `components/screen.rs`; see schemas/ipc/v1).

public enum Phase5Requests {
    /// The Screen Engine's state. While capture is on, the core starts the helper to report its
    /// permissions; while it is off, no helper runs.
    public enum ScreenStatusGet: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ScreenStatusResultPayload
        public static let type = "screen.status"; public static let responseType = "screen.status_result"
    }
    public enum ScreenCaptureNow: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ScreenCapturedPayload
        public static let type = "screen.capture_now"; public static let responseType = "screen.captured"
    }
    public enum ScreenClearHistory: CoreRequest {
        public typealias Payload = EmptyPayload; public typealias Response = ScreenHistoryClearedPayload
        public static let type = "screen.clear_history"; public static let responseType = "screen.history_cleared"
    }
    public enum ScreenRequestPermission: CoreRequest {
        public typealias Payload = ScreenRequestPermissionPayload; public typealias Response = ScreenPermissionResultPayload
        public static let type = "screen.request_permission"; public static let responseType = "screen.permission_result"
    }

    public static let all: [any CoreRequest.Type] = [
        ScreenStatusGet.self, ScreenCaptureNow.self, ScreenClearHistory.self, ScreenRequestPermission.self,
    ]
}

public enum NativePermission: String, Codable, Sendable, CaseIterable {
    case screenRecording = "screen_recording", accessibility

    /// The name System Settings shows for the Accessibility permission of apps like this one: macOS
    /// 27.3 moved them to a list of its own and keeps "Accessibility" for screen readers and the like.
    public static var accessibilityMoved: Bool {
        if #available(macOS 27.3, *) { true } else { false }
    }

    /// The System Settings pane that grants it.
    public var settingsURL: URL {
        switch self {
        case .screenRecording: URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")!
        case .accessibility: URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")!
        }
    }
}

public enum ScreenCaptureOutcome: String, Codable, Sendable { case captured, unchanged, excluded }

public struct ScreenPermissionState: WirePayload {
    /// nil while no helper runs (capture off).
    public var screenRecording: Bool?
    public var accessibility: Bool?
    enum CodingKeys: String, CodingKey, CaseIterable { case screenRecording = "screen_recording", accessibility }
    public init(screenRecording: Bool?, accessibility: Bool?) {
        self.screenRecording = screenRecording; self.accessibility = accessibility
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenCaptureInfo: WirePayload, Identifiable {
    public var id: UUID
    public var capturedAt: Date
    public var displayID: Int
    public var width: Int
    public var height: Int
    public var appBundleID: String?
    public var appName: String?
    public var textChars: Int
    public var contentHash: String
    public var perceptualHash: String
    public var redactedFields: Int
    public var usedInPrompt: Bool
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, capturedAt = "captured_at", displayID = "display_id", width, height, appBundleID = "app_bundle_id"
        case appName = "app_name", textChars = "text_chars", contentHash = "content_hash"
        case perceptualHash = "perceptual_hash", redactedFields = "redacted_fields", usedInPrompt = "used_in_prompt"
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenCounters: WirePayload {
    public var captured: Int
    public var unchanged: Int
    public var excluded: Int
    public var failed: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case captured, unchanged, excluded, failed }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenStatus: WirePayload {
    public var enabled: Bool
    /// A helper executable was found by the core.
    public var available: Bool
    public var executable: String?
    public var helperRunning: Bool
    public var helperPID: Int?
    public var permissions: ScreenPermissionState
    public var captureIntervalSeconds: Int
    public var retentionHours: Int
    public var history: Int
    public var lastCapture: ScreenCaptureInfo?
    public var lastError: String?
    public var counters: ScreenCounters
    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled, available, executable, helperRunning = "helper_running", helperPID = "helper_pid", permissions
        case captureIntervalSeconds = "capture_interval_seconds", retentionHours = "retention_hours", history
        case lastCapture = "last_capture", lastError = "last_error", counters
    }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenStatusResultPayload: WirePayload {
    public var status: ScreenStatus
    enum CodingKeys: String, CodingKey, CaseIterable { case status }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenCapturedPayload: WirePayload {
    public var outcome: ScreenCaptureOutcome
    public var capture: ScreenCaptureInfo?
    /// The text as the model would see it (before the prompt's 5 % cap).
    public var text: String?
    public var frontmostApp: String?
    enum CodingKeys: String, CodingKey, CaseIterable { case outcome, capture, text, frontmostApp = "frontmost_app" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenHistoryClearedPayload: WirePayload {
    public var cleared: Int
    enum CodingKeys: String, CodingKey, CaseIterable { case cleared }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenRequestPermissionPayload: WirePayload {
    public var permission: NativePermission
    public init(permission: NativePermission) { self.permission = permission }
    enum CodingKeys: String, CodingKey, CaseIterable { case permission }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}

public struct ScreenPermissionResultPayload: WirePayload {
    public var permission: NativePermission
    public var granted: Bool
    public var settingsURL: String
    enum CodingKeys: String, CodingKey, CaseIterable { case permission, granted, settingsURL = "settings_url" }
    public static let wireKeys = Set(CodingKeys.allCases.map(\.rawValue))
}
