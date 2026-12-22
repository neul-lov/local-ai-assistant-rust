import CoreGraphics
import CoreText
import Foundation
@testable import LAINativeHelperKit

enum HelperRepo {
    static let root: URL = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent()

    /// The helper built by `swift build` / `swift test` (the same places the core looks).
    static let helperBinary: URL? = {
        let build = root.appendingPathComponent("apps/macos/.build")
        let candidates = ["debug", "release", "arm64-apple-macosx/debug", "x86_64-apple-macosx/debug",
                          "arm64-apple-macosx/release", "x86_64-apple-macosx/release"]
            .map { build.appendingPathComponent($0).appendingPathComponent("LAINativeHelper") }
        return candidates.first { FileManager.default.isExecutableFile(atPath: $0.path) }
    }()
    static var helperAvailable: Bool { helperBinary != nil }
}

/// A white RGB image of `width`×`height` pixels with `draw` applied.
func makeImage(width: Int, height: Int, _ draw: (CGContext) -> Void = { _ in }) -> CGImage {
    let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                            space: CGColorSpaceCreateDeviceRGB(),
                            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    draw(context)
    return context.makeImage()!
}

/// Renders text lines like a window would show them (system font, 2x scale), top to bottom.
func renderText(_ lines: [String], pointSize: CGFloat = 22, scale: CGFloat = 2) -> CGImage {
    let lineHeight: CGFloat = pointSize * 2
    let widthPoints: CGFloat = 1100
    let heightPoints = lineHeight * CGFloat(lines.count) + 40
    return makeImage(width: Int(widthPoints * scale), height: Int(heightPoints * scale)) { context in
        context.scaleBy(x: scale, y: scale)
        let font = CTFontCreateUIFontForLanguage(.system, pointSize, "ko" as CFString)!
        for (index, line) in lines.enumerated() {
            let attributes: [NSAttributedString.Key: Any] = [
                NSAttributedString.Key(kCTFontAttributeName as String): font,
                NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(red: 0, green: 0, blue: 0, alpha: 1),
            ]
            let ctLine = CTLineCreateWithAttributedString(NSAttributedString(string: line, attributes: attributes))
            context.textPosition = CGPoint(x: 24, y: heightPoints - 20 - lineHeight * CGFloat(index + 1) + pointSize * 0.6)
            CTLineDraw(ctLine, context)
        }
    }
}

/// Characters in `actual` that would have to change to get `expected` (whitespace ignored).
func characterAccuracy(expected: String, actual: String) -> Double {
    let a = Array(expected.filter { !$0.isWhitespace })
    let b = Array(actual.filter { !$0.isWhitespace })
    guard !a.isEmpty else { return b.isEmpty ? 1 : 0 }
    var previous = Array(0...b.count)
    for i in 1...a.count {
        var current = [i] + Array(repeating: 0, count: b.count)
        for j in stride(from: 1, through: b.count, by: 1) {
            current[j] = min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (a[i - 1] == b[j - 1] ? 0 : 1))
        }
        previous = current
    }
    return max(0, 1 - Double(previous[b.count]) / Double(a.count))
}

// MARK: - fakes for the capture engine

final class Calls: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String] = []
    func add(_ item: String) { lock.withLock { items.append(item) } }
    func count(_ item: String) -> Int { lock.withLock { items.filter { $0 == item }.count } }
}

struct FakePermissions: PermissionChecking {
    var granted: NativePermissions
    /// Apps the user did not allow (macOS 27.3 "Choose Apps").
    var denied: Set<String> = []
    func mayAccess(bundleID: String?) -> Bool { bundleID.map { !denied.contains($0) } ?? false }
    func current() -> NativePermissions { granted }
    func request(_ permission: NativePermission) -> Bool { true }
}

final class FakeFrontmost: FrontmostProviding, @unchecked Sendable {
    private let lock = NSLock()
    private var apps: [FrontmostApp]
    let calls: Calls
    private let background: [FrontmostApp]
    init(_ apps: [FrontmostApp], background: [FrontmostApp] = [], calls: Calls) {
        self.apps = apps; self.background = background; self.calls = calls
    }
    func visibleApps() -> [FrontmostApp] { lock.withLock { [apps[0]] + background } }
    func frontmost() -> FrontmostApp {
        calls.add("frontmost")
        return lock.withLock { apps.count > 1 ? apps.removeFirst() : apps[0] }
    }
    func windowFrames(pid: Int) -> [CGRect] { [CGRect(x: 0, y: 0, width: 800, height: 600)] }
}

struct FakeSecureFields: SecureFieldLocating {
    var frames: [CGRect]
    /// Processes that do not answer.
    var silent: Set<Int> = []
    func secureFieldFrames(pid: Int) -> [CGRect]? { silent.contains(pid) ? nil : frames }
}

final class FakeFrames: FrameSource, @unchecked Sendable {
    let calls: Calls
    let image: CGImage
    private(set) var lastExcluded: [String] = []
    private(set) var lastOnlyPIDs: Set<Int>?
    init(image: CGImage, calls: Calls) { self.image = image; self.calls = calls }
    func capture(excludingBundleIDs: [String], onlyPIDs: Set<Int>?, preferredFrames: [CGRect]) async throws -> CapturedFrame {
        calls.add("capture")
        lastExcluded = excludingBundleIDs
        lastOnlyPIDs = onlyPIDs
        return CapturedFrame(image: image, displayID: 1,
                             displayFrame: CGRect(x: 0, y: 0, width: image.width / 2, height: image.height / 2))
    }
}

struct FakeRecognizer: TextRecognizing {
    let calls: Calls
    var text = "recognized"
    func text(in image: CGImage, maxChars: Int) async throws -> String {
        calls.add("ocr")
        return String(text.prefix(maxChars))
    }
}

func app(_ id: String, pid: Int = 77) -> FrontmostApp {
    FrontmostApp(bundleID: id, name: id.components(separatedBy: ".").last, pid: pid)
}
