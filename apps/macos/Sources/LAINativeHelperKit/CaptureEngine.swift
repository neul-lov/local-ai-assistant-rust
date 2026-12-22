import CoreGraphics
import Foundation

/// One capture attempt, in the order the privacy rules need:
///
/// 1. the frontmost app is checked against the exclusion list **before any pixel is read**;
/// 2. Screen Recording (and, for redaction, Accessibility) must be granted;
/// 3. with redaction on, only apps whose windows may be read are in the frame: an app the user did
///    not allow (macOS 27.3 asks per app) or that does not answer could show a password field that
///    nobody can find, so it is left out, and when it is in front nothing is captured;
///    the excluded apps' windows are always filtered out;
/// 4. the frontmost app is checked again (the user may have switched meanwhile): to an excluded
///    app → nothing is kept; to another app → the frame is discarded and taken again, because the
///    password-field rectangles collected for the first app do not cover the new one;
/// 5. password fields are blacked out;
/// 6. the difference hash is compared with the previous one: unchanged frames skip OCR;
/// 7. Vision reads the text.
public final class CaptureEngine: Sendable {
    /// How many times one capture may be retaken when the frontmost app changes mid-capture.
    public static let maxCaptureAttempts = 3
    /// Time for reading the background apps' windows; apps not reached by then are left out.
    public static let backgroundScanSeconds: TimeInterval = 3

    public let permissions: any PermissionChecking
    public let frontmost: any FrontmostProviding
    public let secureFields: any SecureFieldLocating
    public let frames: any FrameSource
    public let recognizer: any TextRecognizing

    public init(permissions: any PermissionChecking = SystemPermissions(),
                frontmost: any FrontmostProviding = SystemFrontmost(),
                secureFields: any SecureFieldLocating = AccessibilitySecureFields(),
                frames: any FrameSource = ScreenCaptureKitSource(),
                recognizer: any TextRecognizing = VisionTextRecognizer()) {
        self.permissions = permissions
        self.frontmost = frontmost
        self.secureFields = secureFields
        self.frames = frames
        self.recognizer = recognizer
    }

    public func capture(_ request: CaptureRequest) async throws -> CaptureResult {
        for attempt in 1...Self.maxCaptureAttempts {
            let app = frontmost.frontmost()
            if request.excludes(app) { return CaptureResult(outcome: .excluded, frontmost: app) }
            let granted = permissions.current()
            guard granted.screenRecording else {
                throw HelperError("permission_denied", "Screen Recording permission is not granted")
            }
            var secureRects: [CGRect] = []
            var onlyPIDs: Set<Int>?
            if request.redactSecureFields {
                guard granted.accessibility else {
                    throw HelperError("accessibility_required",
                                      "Accessibility permission is needed to black out password fields")
                }
                guard let pid = app.pid, permissions.mayAccess(bundleID: app.bundleID),
                      let rects = secureFields.secureFieldFrames(pid: pid) else {
                    return CaptureResult(outcome: .excluded, frontmost: app)
                }
                secureRects = rects
                var readable: Set<Int> = [pid]
                let deadline = Date().addingTimeInterval(Self.backgroundScanSeconds)
                for other in frontmost.visibleApps() where other.pid != pid && !request.excludes(other) {
                    guard Date() < deadline else { break }
                    guard let otherPID = other.pid, permissions.mayAccess(bundleID: other.bundleID),
                          let more = secureFields.secureFieldFrames(pid: otherPID) else { continue }
                    readable.insert(otherPID)
                    secureRects += more
                }
                onlyPIDs = readable
            }
            let preferred = app.pid.map { frontmost.windowFrames(pid: $0) } ?? []
            let frame = try await frames.capture(excludingBundleIDs: request.excludedBundleIDs, onlyPIDs: onlyPIDs,
                                                 preferredFrames: preferred)
            let after = frontmost.frontmost()
            if request.excludes(after) { return CaptureResult(outcome: .excluded, frontmost: after) }
            guard after.pid == app.pid else {
                // The user switched to another app while the frame was being taken: the password
                // field rectangles belong to the old app and the new app's fields are not masked.
                // Discard this frame and take it again (or give up rather than leak it).
                if attempt < Self.maxCaptureAttempts { continue }
                throw HelperError("capture_unstable",
                                  "the frontmost app changed while the screen was being captured")
            }

            var image = frame.image
            var redacted = 0
            if !secureRects.isEmpty {
                guard let blacked = Redactor.blackOut(image, rects: secureRects, displayFrame: frame.displayFrame) else {
                    throw HelperError("redaction_failed", "password fields could not be blacked out")
                }
                image = blacked.0
                redacted = blacked.1
            }
            guard let bits = DifferenceHash.hash(image) else {
                throw HelperError("hash_failed", "the frame could not be hashed")
            }
            let hash = DifferenceHash.hex(bits)
            if let previous = request.previousHash.flatMap(DifferenceHash.parse),
               DifferenceHash.distance(previous, bits) <= request.unchangedDistance {
                return CaptureResult(outcome: .unchanged, frontmost: after, perceptualHash: hash,
                                     displayID: frame.displayID, width: image.width, height: image.height,
                                     redactedFields: redacted)
            }
            let text = request.extractText ? try await recognizer.text(in: image, maxChars: request.maxTextChars) : nil
            return CaptureResult(outcome: .captured, frontmost: after, perceptualHash: hash, displayID: frame.displayID,
                                 width: image.width, height: image.height, text: text, redactedFields: redacted)
        }
        // The loop either returns or throws on its last attempt.
        throw HelperError("capture_unstable", "the frontmost app changed while the screen was being captured")
    }
}
