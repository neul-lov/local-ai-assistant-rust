import Foundation

// The helper side of the core <-> LAINativeHelper protocol (JSON lines over stdin/stdout).
// Mirror of `lai-contracts` `components/screen.rs` (helper protocol section). The core decodes
// these with unknown keys rejected, so every type encodes exactly its listed keys.

/// Protocol version reported in `hello`; the core refuses any other.
public let helperProtocolVersion = 1

/// The app in front. Learned from the window list and the running-application table: no pixels.
public struct FrontmostApp: Codable, Sendable, Equatable {
    public var bundleID: String?
    public var name: String?
    public var pid: Int?
    public init(bundleID: String?, name: String?, pid: Int?) {
        self.bundleID = bundleID; self.name = name; self.pid = pid
    }
    enum CodingKeys: String, CodingKey { case bundleID = "bundle_id", name, pid }
}

public struct NativePermissions: Codable, Sendable, Equatable {
    public var screenRecording: Bool
    public var accessibility: Bool
    public init(screenRecording: Bool, accessibility: Bool) {
        self.screenRecording = screenRecording; self.accessibility = accessibility
    }
    enum CodingKeys: String, CodingKey { case screenRecording = "screen_recording", accessibility }
}

public enum NativePermission: String, Codable, Sendable { case screenRecording = "screen_recording", accessibility }

public struct CaptureRequest: Codable, Sendable, Equatable {
    /// Bundle ids never captured: compared with the frontmost app before reading, and their
    /// windows are filtered out of the frame.
    public var excludedBundleIDs: [String]
    public var redactSecureFields: Bool
    public var extractText: Bool
    /// 16 hex digits; a frame within `unchangedDistance` bits of it is reported unchanged (no OCR).
    public var previousHash: String?
    public var unchangedDistance: Int
    public var maxTextChars: Int
    public init(excludedBundleIDs: [String], redactSecureFields: Bool, extractText: Bool = true,
                previousHash: String? = nil, unchangedDistance: Int = 4, maxTextChars: Int = 20_000) {
        self.excludedBundleIDs = excludedBundleIDs; self.redactSecureFields = redactSecureFields
        self.extractText = extractText; self.previousHash = previousHash
        self.unchangedDistance = unchangedDistance; self.maxTextChars = maxTextChars
    }
    enum CodingKeys: String, CodingKey {
        case excludedBundleIDs = "excluded_bundle_ids", redactSecureFields = "redact_secure_fields"
        case extractText = "extract_text", previousHash = "previous_hash"
        case unchangedDistance = "unchanged_distance", maxTextChars = "max_text_chars"
    }

    /// Case-insensitive exact match on the bundle id.
    public func excludes(_ app: FrontmostApp) -> Bool {
        guard let id = app.bundleID?.lowercased() else { return false }
        return excludedBundleIDs.contains { $0.lowercased() == id }
    }
}

public enum CaptureOutcome: String, Codable, Sendable { case captured, unchanged, excluded }

public struct CaptureResult: Codable, Sendable, Equatable {
    public var outcome: CaptureOutcome
    public var frontmost: FrontmostApp
    public var perceptualHash: String?
    public var displayID: Int?
    public var width: Int?
    public var height: Int?
    public var text: String?
    public var redactedFields: Int
    public init(outcome: CaptureOutcome, frontmost: FrontmostApp, perceptualHash: String? = nil,
                displayID: Int? = nil, width: Int? = nil, height: Int? = nil, text: String? = nil,
                redactedFields: Int = 0) {
        self.outcome = outcome; self.frontmost = frontmost; self.perceptualHash = perceptualHash
        self.displayID = displayID; self.width = width; self.height = height; self.text = text
        self.redactedFields = redactedFields
    }
    enum CodingKeys: String, CodingKey {
        case outcome, frontmost, perceptualHash = "perceptual_hash", displayID = "display_id", width, height, text
        case redactedFields = "redacted_fields"
    }
}

/// An error the core maps to a code: `permission_denied`, `accessibility_required`, `not_found`,
/// `invalid` or anything else (internal).
public struct HelperError: Error, Sendable, Equatable {
    public var code: String
    public var message: String
    public init(_ code: String, _ message: String) { self.code = code; self.message = message }
}
