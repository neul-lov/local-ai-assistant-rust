import CoreGraphics
import Foundation

/// One capture attempt, in the order the privacy rules need:
///
/// 1. the frontmost app is checked against the exclusion list **before any pixel is read**;
/// 2. Screen Recording (and, for redaction, Accessibility) must be granted;
/// 3. the frame is taken with the excluded apps' windows filtered out;
/// 4. the frontmost app is checked again (the user may have switched meanwhile);
/// 5. password fields are blacked out;
/// 6. the difference hash is compared with the previous one: unchanged frames skip OCR;
/// 7. Vision reads the text.
public final class CaptureEngine: Sendable {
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
        let app = frontmost.frontmost()
        if request.excludes(app) { return CaptureResult(outcome: .excluded, frontmost: app) }
        let granted = permissions.current()
        guard granted.screenRecording else {
            throw HelperError("permission_denied", "Screen Recording permission is not granted")
        }
        var secureRects: [CGRect] = []
        if request.redactSecureFields {
            guard granted.accessibility else {
                throw HelperError("accessibility_required",
                                  "Accessibility permission is needed to black out password fields")
            }
            if let pid = app.pid { secureRects = secureFields.secureFieldFrames(pid: pid) }
        }
        let preferred = app.pid.map { frontmost.windowFrames(pid: $0) } ?? []
        let frame = try await frames.capture(excludingBundleIDs: request.excludedBundleIDs, preferredFrames: preferred)
        let after = frontmost.frontmost()
        if request.excludes(after) { return CaptureResult(outcome: .excluded, frontmost: after) }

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
            return CaptureResult(outcome: .unchanged, frontmost: app, perceptualHash: hash,
                                 displayID: frame.displayID, width: image.width, height: image.height,
                                 redactedFields: redacted)
        }
        let text = request.extractText ? try await recognizer.text(in: image, maxChars: request.maxTextChars) : nil
        return CaptureResult(outcome: .captured, frontmost: app, perceptualHash: hash, displayID: frame.displayID,
                             width: image.width, height: image.height, text: text, redactedFields: redacted)
    }
}
