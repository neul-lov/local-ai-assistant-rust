import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

/// TCC permissions: Screen Recording (frames) and Accessibility (password fields).
public protocol PermissionChecking: Sendable {
    func current() -> NativePermissions
    /// Whether this app's windows may be read and operated through Accessibility. Since macOS 27.3
    /// the user can allow single apps only ("System & App Protection Override" › Choose Apps), and
    /// `current().accessibility` is already true when one app is allowed.
    func mayAccess(bundleID: String?) -> Bool
    /// Shows the system prompt (macOS shows it at most once per app); whether it is granted now.
    func request(_ permission: NativePermission) -> Bool
}

public struct SystemPermissions: PermissionChecking {
    public init() {}

    public func current() -> NativePermissions {
        NativePermissions(screenRecording: CGPreflightScreenCaptureAccess(), accessibility: AXIsProcessTrusted())
    }

    public func mayAccess(bundleID: String?) -> Bool {
        AppAccess.allowed(bundleID: bundleID)
    }

    public func request(_ permission: NativePermission) -> Bool {
        switch permission {
        case .screenRecording:
            return CGRequestScreenCaptureAccess()
        case .accessibility:
            let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
            return AXIsProcessTrustedWithOptions(options)
        }
    }
}

/// Per-app Accessibility access (macOS 27.3 and later; before that access was for all apps).
public enum AppAccess {
    /// The two constants are looked up at run time so that the helper still builds with older SDKs.
    private static func constant(_ name: String) -> CFString? {
        guard let symbol = dlsym(UnsafeMutableRawPointer(bitPattern: -2), name) else { return nil } // RTLD_DEFAULT
        return symbol.assumingMemoryBound(to: CFString?.self).pointee
    }

    /// Never shows a prompt. An app without a bundle identifier cannot be chosen one by one, so it
    /// needs access to all apps.
    public static func allowed(bundleID: String?) -> Bool {
        guard AXIsProcessTrusted() else { return false }
        guard #available(macOS 27.3, *) else { return true }
        guard let key = constant("kAXTrustedCheckOptionTargetBundleIdentifier"),
              let all = constant("kAXTrustedCheckTargetAllApplications") else { return false }
        let target = bundleID.map { $0 as CFString } ?? all
        return AXIsProcessTrustedWithOptions([key: target] as CFDictionary)
    }
}

/// The frontmost app, from the on-screen window list (front to back) and the running-application
/// table. Reads window metadata only, never pixels.
public protocol FrontmostProviding: Sendable {
    func frontmost() -> FrontmostApp
    /// Global frames (points, top-left origin) of the frontmost app's normal on-screen windows.
    func windowFrames(pid: Int) -> [CGRect]
    /// Every app with a normal window on screen, front to back, each once.
    func visibleApps() -> [FrontmostApp]
}

public struct SystemFrontmost: FrontmostProviding {
    public init() {}

    private static func windows() -> [[String: Any]] {
        let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
        return (CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]]) ?? []
    }

    public func frontmost() -> FrontmostApp {
        let me = Int(ProcessInfo.processInfo.processIdentifier)
        for window in Self.windows() {
            guard (window[kCGWindowLayer as String] as? Int) == 0,
                  let pid = window[kCGWindowOwnerPID as String] as? Int, pid != me,
                  (window[kCGWindowAlpha as String] as? Double ?? 1) > 0 else { continue }
            let app = NSRunningApplication(processIdentifier: pid_t(pid))
            return FrontmostApp(bundleID: app?.bundleIdentifier,
                                name: app?.localizedName ?? window[kCGWindowOwnerName as String] as? String, pid: pid)
        }
        if let app = NSWorkspace.shared.frontmostApplication {
            return FrontmostApp(bundleID: app.bundleIdentifier, name: app.localizedName, pid: Int(app.processIdentifier))
        }
        return FrontmostApp(bundleID: nil, name: nil, pid: nil)
    }

    public func visibleApps() -> [FrontmostApp] {
        let me = Int(ProcessInfo.processInfo.processIdentifier)
        var seen: Set<Int> = [me]
        return Self.windows().compactMap { window in
            guard (window[kCGWindowLayer as String] as? Int) == 0,
                  let pid = window[kCGWindowOwnerPID as String] as? Int, seen.insert(pid).inserted else { return nil }
            let app = NSRunningApplication(processIdentifier: pid_t(pid))
            return FrontmostApp(bundleID: app?.bundleIdentifier, name: app?.localizedName, pid: pid)
        }
    }

    public func windowFrames(pid: Int) -> [CGRect] {
        Self.windows().compactMap { window in
            guard (window[kCGWindowLayer as String] as? Int) == 0,
                  window[kCGWindowOwnerPID as String] as? Int == pid,
                  let bounds = window[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else { return nil }
            return rect
        }
    }
}

/// Frames of password fields (`AXSecureTextField`) in an app's windows, via Accessibility.
public protocol SecureFieldLocating: Sendable {
    /// nil when the app's windows could not be read: its password fields are then unknown, and it
    /// must not be captured.
    func secureFieldFrames(pid: Int) -> [CGRect]?
}

public struct AccessibilitySecureFields: SecureFieldLocating {
    /// Upper bound on visited elements per app (deep web pages).
    public var maxElements = 6000
    public init() {}

    public func secureFieldFrames(pid: Int) -> [CGRect]? {
        let app = AXUIElementCreateApplication(pid_t(pid))
        AXUIElementSetMessagingTimeout(app, 0.5)
        var frames: [CGRect] = []
        guard let windows = Self.children(of: app, attribute: kAXWindowsAttribute) else { return nil }
        var stack: [(AXUIElement, Int)] = windows.map { ($0, 0) }
        var visited = 0
        while visited < maxElements, let next = stack.popLast() {
            let (element, depth) = next
            visited += 1
            let role = Self.string(element, kAXRoleAttribute)
            let subrole = Self.string(element, kAXSubroleAttribute)
            if subrole == "AXSecureTextField" || role == "AXSecureTextField" {
                guard let frame = Self.frame(of: element) else { return nil }
                frames.append(frame)
                continue
            }
            if depth < 60 {
                guard let children = Self.children(of: element, attribute: kAXChildrenAttribute) else { return nil }
                stack.append(contentsOf: children.map { ($0, depth + 1) })
            }
        }
        return frames
    }

    private static func string(_ element: AXUIElement, _ attribute: String) -> String? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success else { return nil }
        return value as? String
    }

    /// nil when macOS or the app refused or did not answer (not when there are simply no children).
    private static func children(of element: AXUIElement, attribute: String) -> [AXUIElement]? {
        var value: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element, attribute as CFString, &value)
        if status == .apiDisabled || status == .cannotComplete { return nil }
        guard status == .success, let array = value as? [AnyObject] else { return [] }
        return array.compactMap { item in
            CFGetTypeID(item) == AXUIElementGetTypeID() ? (item as! AXUIElement) : nil
        }
    }

    private static func frame(of element: AXUIElement) -> CGRect? {
        var positionValue: CFTypeRef?
        var sizeValue: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &positionValue) == .success,
              AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &sizeValue) == .success,
              let positionValue, let sizeValue,
              CFGetTypeID(positionValue) == AXValueGetTypeID(), CFGetTypeID(sizeValue) == AXValueGetTypeID()
        else { return nil }
        var point = CGPoint.zero
        var size = CGSize.zero
        guard AXValueGetValue(positionValue as! AXValue, .cgPoint, &point),
              AXValueGetValue(sizeValue as! AXValue, .cgSize, &size) else { return nil }
        return CGRect(origin: point, size: size)
    }
}
