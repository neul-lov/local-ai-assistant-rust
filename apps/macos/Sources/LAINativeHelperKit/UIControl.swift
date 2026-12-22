import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

// UI-level computer control (opt-in): read an app's accessibility tree and act on its elements.
//
// The core decides *whether* an action may run (the `automation.ui_control_enabled` switch, the
// user's per-app approval, a fresh confirmation for send/delete/buy/submit); this file is the
// mechanism and its fixed boundaries, which hold whatever the core asks:
//
//   * Apps are addressed by bundle id or name and must be running. Terminals and shells, System
//     Settings, Keychain Access, password managers and this assistant itself are refused
//     (`UIRules.refusedReason`). There is no shell, no script and no file access here.
//   * Elements are addressed by the path id `ui.snapshot` reported, and every action re-checks
//     that the element at that path still has the role and label the caller expects, so a window
//     that changed in between is not acted on by mistake.
//   * Secure text fields (passwords) are never read (their value is not reported) and never
//     clicked, typed into or focused.
//   * Clicks are accessibility actions (`AXPress`), text goes in through the accessibility API
//     (`AXSelectedText` of a focused text element), keys are a small allowlist posted to the
//     target app's process only, and scrolling moves an `AXScrollArea`'s scroll bar. No mouse
//     event is synthesised and no global key event is posted.

// --------------------------------------------------------------------------- wire models

public struct UIElementInfo: Codable, Sendable, Equatable {
    public var id: String
    public var role: String
    public var subrole: String?
    public var label: String?
    public var value: String?
    public var enabled: Bool
    public var focused: Bool
    public var actions: [String]
    public var depth: Int
    enum CodingKeys: String, CodingKey { case id, role, subrole, label, value, enabled, focused, actions, depth }
}

public struct UISnapshotReply: Codable, Sendable, Equatable {
    public var bundleID: String
    public var app: String
    public var pid: Int
    public var window: String?
    public var elements: [UIElementInfo]
    public var truncated: Bool
    enum CodingKeys: String, CodingKey {
        case bundleID = "bundle_id", app, pid, window, elements, truncated
    }
}

public struct UIActionReply: Codable, Sendable, Equatable {
    public var done: Bool
    public var bundleID: String
    public var element: String?
    public var detail: String
    enum CodingKeys: String, CodingKey { case done, bundleID = "bundle_id", element, detail }
}

public struct UITargetArgs: Decodable, Sendable {
    public var app: String
}

public struct UIElementArgs: Decodable, Sendable {
    public var app: String
    public var elementID: String
    public var expectRole: String?
    public var expectLabel: String?
    enum CodingKeys: String, CodingKey {
        case app, elementID = "element_id", expectRole = "expect_role", expectLabel = "expect_label"
    }
}

public struct UITypeArgs: Decodable, Sendable {
    public var app: String
    public var elementID: String
    public var expectRole: String?
    public var expectLabel: String?
    public var text: String
    enum CodingKeys: String, CodingKey {
        case app, elementID = "element_id", expectRole = "expect_role", expectLabel = "expect_label", text
    }
}

public struct UIKeyArgs: Decodable, Sendable {
    public var app: String
    public var key: String
    public var modifiers: [String]?
}

public struct UIScrollArgs: Decodable, Sendable {
    public var app: String
    public var elementID: String?
    public var direction: String
    public var amount: Int?
    enum CodingKeys: String, CodingKey { case app, elementID = "element_id", direction, amount }
}

// --------------------------------------------------------------------------- rules

public enum UIRules {
    public static let maxElements = 250
    public static let maxDepth = 14
    public static let maxTextLength = 4_000

    /// Bundle ids that are never read or controlled.
    public static let refusedBundleIDs: Set<String> = [
        // terminals and shells
        "com.apple.Terminal", "com.googlecode.iterm2", "dev.warp.Warp-Stable", "dev.warp.Warp",
        "io.alacritty", "org.alacritty", "net.kovidgoyal.kitty", "com.github.wez.wezterm",
        "com.mitchellh.ghostty", "co.zeit.hyper", "com.panic.Prompt3", "com.termius-dmg.mac",
        "com.apple.ScriptEditor2", "com.apple.Automator",
        // system security and privacy, credentials
        "com.apple.systempreferences", "com.apple.Settings", "com.apple.settings.PrivacySecurity.extension",
        "com.apple.keychainaccess", "com.apple.Passwords", "com.apple.SecurityAgent",
        "com.apple.LocalAuthentication.UIAgent", "com.apple.coreservices.uiagent",
        "com.1password.1password", "com.agilebits.onepassword7", "com.agilebits.onepassword-osx",
        "com.bitwarden.desktop", "com.lastpass.LastPass", "com.dashlane.Dashlane",
        "org.keepassxc.keepassxc", "com.enpass.Enpass-Desktop", "com.nordpass.macos.NordPass",
        // this assistant (its approval UI) and its helper
        "com.localaiassistant.app", "com.localaiassistant.core",
    ]

    public static func refusedReason(bundleID: String?, pid: pid_t) -> String? {
        if pid == ProcessInfo.processInfo.processIdentifier || pid == getppid() {
            return "this assistant's own windows (including its approvals) are never controlled"
        }
        guard let id = bundleID else { return "apps without a bundle identifier are not controlled" }
        if id.hasPrefix("com.localaiassistant") {
            return "this assistant's own windows (including its approvals) are never controlled"
        }
        if refusedBundleIDs.contains(id) || id.hasPrefix("com.1password") || id.hasPrefix("com.agilebits") {
            return "\(id) is never controlled (terminals, system security settings and password managers are off limits)"
        }
        return nil
    }

    /// Keys `ui.key` may press. Modifiers: shift, option, control, command; a command shortcut must be
    /// one of `commandLetters` (no quit, no close, no force-quit, no screenshot shortcuts).
    public static let keyCodes: [String: CGKeyCode] = [
        "return": 36, "enter": 76, "tab": 48, "space": 49, "delete": 51, "forward_delete": 117,
        "escape": 53, "left": 123, "right": 124, "down": 125, "up": 126,
        "home": 115, "end": 119, "page_up": 116, "page_down": 121,
        "a": 0, "s": 1, "f": 3, "z": 6, "x": 7, "c": 8, "v": 9, "b": 11, "t": 17, "u": 32, "i": 34, "n": 45,
    ]
    public static let commandLetters: Set<String> = ["a", "c", "v", "x", "z", "f", "n", "s", "t", "b", "i", "u"]

    static func keyCode(_ key: String) -> CGKeyCode? { keyCodes[key] }

    public static func checkKey(_ key: String, modifiers: [String]) throws {
        guard keyCode(key) != nil else { throw HelperError("invalid", "key \(key) is not allowed") }
        let allowedMods: Set<String> = ["shift", "option", "control", "command"]
        guard modifiers.allSatisfy(allowedMods.contains) else {
            throw HelperError("invalid", "unknown modifier")
        }
        let letter = key.count == 1
        if letter && !modifiers.contains("command") {
            throw HelperError("invalid", "type text with ui.type; single letters are only for command shortcuts")
        }
        if modifiers.contains("command") && letter && !commandLetters.contains(key) {
            throw HelperError("invalid", "command-\(key) is not allowed")
        }
        if modifiers.contains("control") && modifiers.contains("command") {
            throw HelperError("invalid", "control-command shortcuts are not allowed")
        }
    }
}

// --------------------------------------------------------------------------- engine

public struct UIControlEngine: Sendable {
    public init() {}

    private func requireTrusted() throws {
        guard AXIsProcessTrusted() else {
            throw HelperError("permission_denied",
                              "Accessibility is not granted (System Settings › Privacy & Security › Accessibility; "
                                  + "since macOS 27.3: System & App Protection Override)")
        }
    }

    /// The running app named by bundle id or (localized) name; refused apps throw.
    private func resolve(_ name: String) throws -> NSRunningApplication {
        let wanted = name.trimmingCharacters(in: .whitespaces)
        guard !wanted.isEmpty, wanted.count <= 200 else { throw HelperError("invalid", "app is empty") }
        let apps = NSWorkspace.shared.runningApplications.filter { $0.activationPolicy == .regular }
        let match = apps.first { $0.bundleIdentifier == wanted }
            ?? apps.first { $0.localizedName?.compare(wanted, options: [.caseInsensitive]) == .orderedSame }
            ?? apps.first { ($0.bundleURL?.deletingPathExtension().lastPathComponent)?
                .compare(wanted, options: [.caseInsensitive]) == .orderedSame }
        guard let app = match else {
            throw HelperError("not_found", "\(wanted) is not running; open it first")
        }
        if let reason = UIRules.refusedReason(bundleID: app.bundleIdentifier, pid: app.processIdentifier) {
            throw HelperError("refused", reason)
        }
        guard AppAccess.allowed(bundleID: app.bundleIdentifier) else {
            throw HelperError("permission_denied",
                              "macOS does not allow controlling \(app.localizedName ?? wanted); the user can add it in "
                                  + "System Settings › Privacy & Security › System & App Protection Override")
        }
        return app
    }

    // ---- AX helpers

    private func attribute(_ element: AXUIElement, _ name: String) -> AnyObject? {
        var value: AnyObject?
        guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else { return nil }
        return value
    }

    private func string(_ element: AXUIElement, _ name: String) -> String? {
        guard let value = attribute(element, name) else { return nil }
        if let s = value as? String { return s.isEmpty ? nil : s }
        if let n = value as? NSNumber { return n.stringValue }
        return nil
    }

    private func children(_ element: AXUIElement) -> [AXUIElement] {
        (attribute(element, kAXChildrenAttribute) as? [AXUIElement]) ?? []
    }

    private func actions(_ element: AXUIElement) -> [String] {
        var names: CFArray?
        guard AXUIElementCopyActionNames(element, &names) == .success,
              let list = names as? [String] else { return [] }
        return list
    }

    private func isSecure(_ element: AXUIElement) -> Bool {
        string(element, kAXRoleAttribute) == "AXSecureTextField"
            || string(element, kAXSubroleAttribute) == "AXSecureTextField"
    }

    private func label(_ element: AXUIElement) -> String? {
        let parts = [kAXTitleAttribute, kAXDescriptionAttribute, "AXLabel", kAXHelpAttribute,
                     kAXPlaceholderValueAttribute]
        for name in parts {
            if let text = string(element, name) { return clip(text, 160) }
        }
        return nil
    }

    private func clip(_ text: String, _ limit: Int) -> String {
        let one = text.replacingOccurrences(of: "\n", with: " ")
        return one.count > limit ? String(one.prefix(limit)) + "…" : one
    }

    /// The focused (else main, else first) window of the app.
    private func window(of app: NSRunningApplication) throws -> AXUIElement {
        let root = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(root, 3)
        if let focused = attribute(root, kAXFocusedWindowAttribute) { return focused as! AXUIElement }
        if let main = attribute(root, kAXMainWindowAttribute) { return main as! AXUIElement }
        if let first = (attribute(root, kAXWindowsAttribute) as? [AXUIElement])?.first { return first }
        throw HelperError("not_found", "\(app.localizedName ?? "the app") has no open window")
    }

    private static let interesting: Set<String> = [
        "AXButton", "AXTextField", "AXTextArea", "AXCheckBox", "AXRadioButton", "AXPopUpButton",
        "AXComboBox", "AXMenuButton", "AXLink", "AXTab", "AXSlider", "AXStaticText", "AXCell",
        "AXRow", "AXMenuItem", "AXSearchField", "AXScrollArea", "AXHeading", "AXImage",
        "AXDisclosureTriangle", "AXIncrementor", "AXSecureTextField", "AXWebArea", "AXToolbar",
        "AXSegmentedControl", "AXOutline", "AXTable", "AXList",
    ]

    // ---- operations

    public func snapshot(_ args: UITargetArgs) throws -> UISnapshotReply {
        try requireTrusted()
        let app = try resolve(args.app)
        let win = try window(of: app)
        var elements: [UIElementInfo] = []
        var truncated = false
        func walk(_ element: AXUIElement, path: String, depth: Int) {
            if elements.count >= UIRules.maxElements { truncated = true; return }
            let role = string(element, kAXRoleAttribute) ?? "AXUnknown"
            let secure = isSecure(element)
            if Self.interesting.contains(role) || secure {
                var value: String?
                if secure {
                    value = nil
                } else if role == "AXTextArea" || role == "AXTextField" || role == "AXStaticText"
                            || role == "AXComboBox" || role == "AXSearchField" || role == "AXCheckBox"
                            || role == "AXRadioButton" || role == "AXSlider" || role == "AXPopUpButton" {
                    value = string(element, kAXValueAttribute).map { clip($0, role == "AXTextArea" ? 1_500 : 300) }
                }
                let lbl = label(element)
                // Static text without text is noise.
                if !(role == "AXStaticText" && value == nil && lbl == nil) {
                    elements.append(UIElementInfo(
                        id: path, role: secure ? "AXSecureTextField" : role,
                        subrole: string(element, kAXSubroleAttribute),
                        label: lbl, value: value,
                        enabled: (attribute(element, kAXEnabledAttribute) as? Bool) ?? true,
                        focused: (attribute(element, kAXFocusedAttribute) as? Bool) ?? false,
                        actions: secure ? [] : actions(element).filter { $0.hasPrefix("AX") }.prefix(4).map { $0 },
                        depth: depth))
                }
            }
            guard depth < UIRules.maxDepth, !secure else { return }
            for (index, child) in children(element).enumerated() {
                walk(child, path: "\(path).\(index)", depth: depth + 1)
                if truncated { return }
            }
        }
        walk(win, path: "w", depth: 0)
        return UISnapshotReply(bundleID: app.bundleIdentifier ?? "", app: app.localizedName ?? "",
                               pid: Int(app.processIdentifier),
                               window: string(win, kAXTitleAttribute).map { clip($0, 200) },
                               elements: elements, truncated: truncated)
    }

    /// The element at `path` in the app's current window, checked against what the caller saw.
    private func element(_ app: NSRunningApplication, _ path: String,
                         expectRole: String?, expectLabel: String?) throws -> AXUIElement {
        let parts = path.split(separator: ".")
        guard parts.first == "w", parts.count <= UIRules.maxDepth + 1 else {
            throw HelperError("invalid", "element_id must come from ui_snapshot")
        }
        var current = try window(of: app)
        for part in parts.dropFirst() {
            guard let index = Int(part), index >= 0 else {
                throw HelperError("invalid", "element_id must come from ui_snapshot")
            }
            let kids = children(current)
            guard index < kids.count else {
                throw HelperError("stale", "the window changed; take a new ui_snapshot")
            }
            current = kids[index]
        }
        if isSecure(current) {
            throw HelperError("refused", "password fields are never read, focused or typed into")
        }
        let role = string(current, kAXRoleAttribute) ?? "AXUnknown"
        if let expectRole, !expectRole.isEmpty, expectRole != role {
            throw HelperError("stale", "the element changed (now \(role)); take a new ui_snapshot")
        }
        if let expectLabel, !expectLabel.isEmpty, label(current) != expectLabel {
            throw HelperError("stale", "the element's label changed; take a new ui_snapshot")
        }
        return current
    }

    public func click(_ args: UIElementArgs) throws -> UIActionReply {
        try requireTrusted()
        let app = try resolve(args.app)
        let target = try element(app, args.elementID, expectRole: args.expectRole, expectLabel: args.expectLabel)
        let available = actions(target)
        for action in [kAXPressAction, kAXConfirmAction, kAXPickAction, kAXShowMenuAction]
        where available.contains(action as String) {
            let status = AXUIElementPerformAction(target, action as CFString)
            guard status == .success else {
                throw HelperError("error", "the app refused the click (\(status.rawValue))")
            }
            return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: args.elementID,
                                 detail: "performed \(action)")
        }
        // Not pressable: focus it instead (a text field, a row).
        if AXUIElementSetAttributeValue(target, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success {
            return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: args.elementID,
                                 detail: "focused (the element has no press action)")
        }
        throw HelperError("unsupported", "this element cannot be clicked through accessibility")
    }

    public func type(_ args: UITypeArgs) throws -> UIActionReply {
        try requireTrusted()
        guard !args.text.isEmpty, args.text.count <= UIRules.maxTextLength else {
            throw HelperError("invalid", "text must be 1 to \(UIRules.maxTextLength) characters")
        }
        let app = try resolve(args.app)
        let target = try element(app, args.elementID, expectRole: args.expectRole, expectLabel: args.expectLabel)
        _ = AXUIElementSetAttributeValue(target, kAXFocusedAttribute as CFString, kCFBooleanTrue)
        // Insert at the cursor (replacing any selection), as typing would.
        var settable = DarwinBoolean(false)
        if AXUIElementIsAttributeSettable(target, kAXSelectedTextAttribute as CFString, &settable) == .success,
           settable.boolValue,
           AXUIElementSetAttributeValue(target, kAXSelectedTextAttribute as CFString, args.text as CFString) == .success {
            return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: args.elementID,
                                 detail: "inserted \(args.text.count) characters")
        }
        // A plain field: append to its value.
        if AXUIElementIsAttributeSettable(target, kAXValueAttribute as CFString, &settable) == .success,
           settable.boolValue {
            let current = (attribute(target, kAXValueAttribute) as? String) ?? ""
            let status = AXUIElementSetAttributeValue(target, kAXValueAttribute as CFString,
                                                      (current + args.text) as CFString)
            if status == .success {
                return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: args.elementID,
                                     detail: "appended \(args.text.count) characters")
            }
        }
        throw HelperError("unsupported", "this element does not accept text through accessibility")
    }

    public func key(_ args: UIKeyArgs) throws -> UIActionReply {
        try requireTrusted()
        let key = args.key.lowercased()
        let modifiers = (args.modifiers ?? []).map { $0.lowercased() }
        try UIRules.checkKey(key, modifiers: modifiers)
        let app = try resolve(args.app)
        guard let code = UIRules.keyCode(key) else { throw HelperError("invalid", "key not allowed") }
        var flags = CGEventFlags()
        if modifiers.contains("shift") { flags.insert(.maskShift) }
        if modifiers.contains("option") { flags.insert(.maskAlternate) }
        if modifiers.contains("control") { flags.insert(.maskControl) }
        if modifiers.contains("command") { flags.insert(.maskCommand) }
        let source = CGEventSource(stateID: .privateState)
        guard let down = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true),
              let up = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false) else {
            throw HelperError("error", "could not create the key event")
        }
        down.flags = flags
        up.flags = flags
        // Only to the target app's process, never to whatever app is in front.
        down.postToPid(app.processIdentifier)
        up.postToPid(app.processIdentifier)
        let combo = (modifiers + [key]).joined(separator: "+")
        return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: nil, detail: "pressed \(combo)")
    }

    public func scroll(_ args: UIScrollArgs) throws -> UIActionReply {
        try requireTrusted()
        let app = try resolve(args.app)
        let up: Bool
        switch args.direction.lowercased() {
        case "up": up = true
        case "down": up = false
        default: throw HelperError("invalid", "direction is up or down")
        }
        let amount = Double(min(max(args.amount ?? 1, 1), 10))
        var area: AXUIElement?
        if let id = args.elementID, !id.isEmpty {
            var node: AXUIElement? = try element(app, id, expectRole: nil, expectLabel: nil)
            while let current = node, area == nil {
                if string(current, kAXRoleAttribute) == "AXScrollArea" { area = current; break }
                node = attribute(current, kAXParentAttribute).map { $0 as! AXUIElement }
            }
        } else {
            func find(_ e: AXUIElement, _ depth: Int) -> AXUIElement? {
                if string(e, kAXRoleAttribute) == "AXScrollArea" { return e }
                guard depth < UIRules.maxDepth else { return nil }
                for child in children(e) { if let hit = find(child, depth + 1) { return hit } }
                return nil
            }
            area = find(try window(of: app), 0)
        }
        guard let scrollArea = area,
              let barObject = attribute(scrollArea, kAXVerticalScrollBarAttribute) else {
            throw HelperError("unsupported", "nothing to scroll there")
        }
        let bar = barObject as! AXUIElement
        let current = (attribute(bar, kAXValueAttribute) as? NSNumber)?.doubleValue ?? 0
        let next = min(max(current + (up ? -0.15 : 0.15) * amount, 0), 1)
        let status = AXUIElementSetAttributeValue(bar, kAXValueAttribute as CFString, NSNumber(value: next))
        guard status == .success else { throw HelperError("unsupported", "the app does not allow scrolling that way") }
        return UIActionReply(done: true, bundleID: app.bundleIdentifier ?? "", element: args.elementID,
                             detail: String(format: "scrolled %@ to %.0f%%", up ? "up" : "down", next * 100))
    }
}
