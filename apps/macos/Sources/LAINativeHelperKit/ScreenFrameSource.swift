import CoreGraphics
import Foundation
import ScreenCaptureKit

/// One captured display. The image stays in this process: it is never written to disk or sent.
public struct CapturedFrame {
    public var image: CGImage
    public var displayID: Int
    /// The display in global coordinates (points, top-left origin).
    public var displayFrame: CGRect
    public init(image: CGImage, displayID: Int, displayFrame: CGRect) {
        self.image = image; self.displayID = displayID; self.displayFrame = displayFrame
    }
}

public protocol FrameSource: Sendable {
    /// Captures the display that holds most of `preferredFrames` (else the main display), with
    /// every window of the excluded apps filtered out by ScreenCaptureKit. With `onlyPIDs`, only
    /// those processes' windows are in the frame at all.
    func capture(excludingBundleIDs: [String], onlyPIDs: Set<Int>?, preferredFrames: [CGRect]) async throws -> CapturedFrame
}

/// ScreenCaptureKit single-frame capture (`SCScreenshotManager`, macOS 14+). The cursor is hidden
/// and the longest side is limited to `maxPixels` (enough for OCR, bounded memory and time).
public struct ScreenCaptureKitSource: FrameSource {
    public var maxPixels: CGFloat = 3072
    public init() {}

    public func capture(excludingBundleIDs excluded: [String], onlyPIDs: Set<Int>?,
                        preferredFrames: [CGRect]) async throws -> CapturedFrame {
        let content: SCShareableContent
        do {
            content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        } catch {
            throw HelperError("permission_denied",
                              "the screen could not be read (Screen Recording permission?): \(error.localizedDescription)")
        }
        guard let display = Self.pick(content.displays, preferredFrames: preferredFrames) else {
            throw HelperError("not_found", "no display to capture")
        }
        let excludedIDs = Set(excluded.map { $0.lowercased() })
        let apps = content.applications.filter { excludedIDs.contains($0.bundleIdentifier.lowercased()) }
        let filter: SCContentFilter
        if let onlyPIDs {
            let included = content.applications.filter {
                onlyPIDs.contains(Int($0.processID)) && !excludedIDs.contains($0.bundleIdentifier.lowercased())
            }
            filter = SCContentFilter(display: display, including: included, exceptingWindows: [])
        } else {
            filter = SCContentFilter(display: display, excludingApplications: apps, exceptingWindows: [])
        }
        let config = SCStreamConfiguration()
        let scale = CGFloat(filter.pointPixelScale)
        var width = filter.contentRect.width * scale
        var height = filter.contentRect.height * scale
        let longest = max(width, height)
        if longest > maxPixels {
            width *= maxPixels / longest
            height *= maxPixels / longest
        }
        config.width = max(1, Int(width.rounded()))
        config.height = max(1, Int(height.rounded()))
        config.showsCursor = false
        let image: CGImage
        do {
            image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        } catch {
            throw HelperError("capture_failed", "the screen capture failed: \(error.localizedDescription)")
        }
        return CapturedFrame(image: image, displayID: Int(display.displayID), displayFrame: display.frame)
    }

    /// The display with the largest overlap with `preferredFrames`, else the main display.
    static func pick(_ displays: [SCDisplay], preferredFrames: [CGRect]) -> SCDisplay? {
        func overlap(_ display: SCDisplay) -> CGFloat {
            preferredFrames.reduce(0) { total, frame in
                let i = frame.intersection(display.frame)
                return total + (i.isNull ? 0 : i.width * i.height)
            }
        }
        if let best = displays.max(by: { overlap($0) < overlap($1) }), overlap(best) > 0 { return best }
        let main = CGMainDisplayID()
        return displays.first { $0.displayID == main } ?? displays.first
    }
}
