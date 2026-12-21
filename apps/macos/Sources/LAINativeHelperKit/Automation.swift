import AppKit
import ApplicationServices
import Carbon
import CoreGraphics
import Darwin
import Foundation

// Computer Control (Phase 7): the native side of the fixed, allowlisted automation adapters.
//
// Only what the core's allowlist needs lives here:
//   * `idleSeconds()` reads how long the user has been idle (`CGEventSource.secondsSinceLastEventType`)
//     so the core can pause automation while the user types or moves the mouse. No event is ever
//     created or posted: this file contains no `CGEvent` construction and no `post(tap:)`.
//   * `permissionsState()` / `requestPermission(_:)` report Accessibility and Apple-events
//     automation permission (Notes).
//   * `listApps()` / `listShortcuts()` are read-only lists.
//   * `openApp(bundleID:)` opens an installed app without activating it.
//   * `createNote(title:body:)` runs one fixed AppleScript template whose only substitutions are
//     escaped string literals (title and HTML body). There is no arbitrary script input.
//   * `runShortcut(name:input:timeout:)` runs one named Shortcut through `/usr/bin/shortcuts` (arguments
//     are argv items, never a shell; the optional input goes through a temporary file).

// --------------------------------------------------------------------------- wire models

public struct AutomationPermissionState: Codable, Sendable, Equatable {
    public var accessibility: Bool
    public var automationTargets: [String]
    public init(accessibility: Bool, automationTargets: [String]) {
        self.accessibility = accessibility; self.automationTargets = automationTargets
    }
    enum CodingKeys: String, CodingKey { case accessibility, automationTargets = "automation_targets" }
}

public struct AutomationAppInfo: Codable, Sendable, Equatable {
    public var bundleID: String
    public var name: String
    public var running: Bool
    public init(bundleID: String, name: String, running: Bool) {
        self.bundleID = bundleID; self.name = name; self.running = running
    }
    enum CodingKeys: String, CodingKey { case bundleID = "bundle_id", name, running }
}

public struct AutomationShortcutInfo: Codable, Sendable, Equatable {
    public var name: String
    public init(name: String) { self.name = name }
}

public struct IdleReply: Codable, Sendable, Equatable {
    public var idleSeconds: Double
    public init(idleSeconds: Double) { self.idleSeconds = idleSeconds }
    enum CodingKeys: String, CodingKey { case idleSeconds = "idle_seconds" }
}

public struct AutomationAppsReply: Codable, Sendable, Equatable {
    public var apps: [AutomationAppInfo]
    public init(apps: [AutomationAppInfo]) { self.apps = apps }
}

public struct AutomationShortcutsReply: Codable, Sendable, Equatable {
    public var shortcuts: [AutomationShortcutInfo]
    public init(shortcuts: [AutomationShortcutInfo]) { self.shortcuts = shortcuts }
}

public struct AutomationOpenAppReply: Codable, Sendable, Equatable {
    public var opened: Bool
    public var bundleID: String
    public var name: String
    public var activated: Bool
    public init(opened: Bool, bundleID: String, name: String, activated: Bool) {
        self.opened = opened; self.bundleID = bundleID; self.name = name; self.activated = activated
    }
    enum CodingKeys: String, CodingKey { case opened, bundleID = "bundle_id", name, activated }
}

public struct AutomationNoteReply: Codable, Sendable, Equatable {
    public var noteID: String
    public var title: String
    public init(noteID: String, title: String) { self.noteID = noteID; self.title = title }
    enum CodingKeys: String, CodingKey { case noteID = "note_id", title }
}

public struct AutomationShortcutReply: Codable, Sendable, Equatable {
    public var ran: Bool
    public var name: String
    public var exitCode: Int
    public init(ran: Bool, name: String, exitCode: Int) {
        self.ran = ran; self.name = name; self.exitCode = exitCode
    }
    enum CodingKeys: String, CodingKey { case ran, name, exitCode = "exit_code" }
}

// --------------------------------------------------------------------------- validation

public enum AutomationRules {
    /// Bundle identifiers accepted by `open_app` and the permission target.
    public static func isValidBundleID(_ id: String) -> Bool {
        let chars = Array(id)
        guard (1...128).contains(chars.count), let first = chars.first, first.isASCII,
              first.isLetter || first.isNumber else { return false }
        return chars.allSatisfy { c in
            c.isASCII && (c.isLetter || c.isNumber || c == "." || c == "_" || c == "-")
        }
    }

    public static func isValidNoteTitle(_ title: String) -> Bool {
        let count = title.count
        guard (1...200).contains(count) else { return false }
        return !title.unicodeScalars.contains { CharacterSet.controlCharacters.contains($0) }
    }

    public static func isValidNoteBody(_ body: String) -> Bool {
        body.count <= 10_000
    }

    public static func isValidShortcutName(_ name: String) -> Bool {
        let count = name.count
        guard (1...128).contains(count), !name.hasPrefix("-") else { return false }
        return !name.unicodeScalars.contains { CharacterSet.controlCharacters.contains($0) }
    }

    public static func isValidShortcutInput(_ input: String?) -> Bool {
        guard let input else { return true }
        return input.count <= 4_000
    }

    /// Escape a Swift string as the contents of an AppleScript string literal.
    ///
    /// Works on Unicode scalars, not Swift `Character`s: a quote or backslash followed by a
    /// combining mark or a zero-width joiner is one `Character` that compares unequal to `"`,
    /// but AppleScript still sees the bare quote and would end the literal there. Every `"` and
    /// `\` scalar is escaped, line breaks become escapes, and the other control and formatting
    /// scalars (C0/C1 controls, line/paragraph separators, bidi controls) are dropped, so nothing
    /// in a title or body can end the literal or reorder how the source reads.
    public static func escapeAppleScript(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        for scalar in text.unicodeScalars {
            switch scalar {
            case "\\": out.append(contentsOf: "\\\\".unicodeScalars)
            case "\"": out.append(contentsOf: "\\\"".unicodeScalars)
            case "\n", "\u{2028}", "\u{2029}", "\u{85}": out.append(contentsOf: "\\n".unicodeScalars)
            case "\r": out.append(contentsOf: "\\r".unicodeScalars)
            case "\t": out.append(contentsOf: "\\t".unicodeScalars)
            default:
                if isDroppedInLiteral(scalar) { continue }
                out.append(scalar)
            }
        }
        return String(out)
    }

    /// Control and bidi-formatting scalars that have no place in a note title or body.
    static func isDroppedInLiteral(_ scalar: Unicode.Scalar) -> Bool {
        switch scalar.value {
        case 0x00...0x1F, 0x7F...0x9F: return true          // C0 / C1 controls (tab, CR, LF handled above)
        case 0x202A...0x202E, 0x2066...0x2069: return true  // bidi embeddings, overrides, isolates
        case 0x200E, 0x200F, 0x061C: return true            // directional marks
        default: return false
        }
    }

    /// HTML-escape on Unicode scalars (a `<` with a combining mark after it is still a `<`).
    public static func escapeHTML(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        for scalar in text.unicodeScalars {
            switch scalar {
            case "&": out.append(contentsOf: "&amp;".unicodeScalars)
            case "<": out.append(contentsOf: "&lt;".unicodeScalars)
            case ">": out.append(contentsOf: "&gt;".unicodeScalars)
            case "\"": out.append(contentsOf: "&quot;".unicodeScalars)
            default: out.append(scalar)
            }
        }
        return String(out)
    }

    /// The one fixed Notes template: no argument becomes script text, only escaped literals.
    public static func noteScript(title: String, body: String) -> String {
        let html = "<div>" + escapeHTML(body).replacingOccurrences(of: "\n", with: "<br>") + "</div>"
        let name = escapeAppleScript(title)
        let content = escapeAppleScript(html)
        return """
        tell application "Notes"
            set theNote to make new note with properties {name: "\(name)", body: "\(content)"}
            return id of theNote
        end tell
        """
    }
}

// --------------------------------------------------------------------------- engine

public struct AutomationEngine: Sendable {
    /// Most bytes kept from one output stream of a `shortcuts` command. Bytes beyond this are
    /// still read and discarded so the child never blocks writing to a full pipe, while memory
    /// stays bounded.
    public static let commandOutputLimit = 64 * 1024
    /// Longest runtime for `shortcuts run`. The core sends a shorter limit (what is left of the
    /// agent's tool call) and waits a little longer than it, so the helper stops the child first
    /// and reports the timeout itself.
    public static let shortcutTimeout: TimeInterval = 55

    /// The limit for one run: the core's value clamped to 1...`shortcutTimeout`.
    public static func shortcutRunTimeout(_ requested: Double?) -> TimeInterval {
        guard let requested, requested.isFinite else { return shortcutTimeout }
        return min(max(requested, 1), shortcutTimeout)
    }
    /// Runtime limit for `shortcuts list` (the core's request timeout is 20 s).
    public static let shortcutListTimeout: TimeInterval = 15

    public init() {}

    // ---- user activity (read-only)

    /// Seconds since the last keyboard or mouse input. Read-only: no event is created or posted.
    public func idleSeconds() -> Double {
        let anyInput = CGEventType(rawValue: UInt32.max)!
        let seconds = CGEventSource.secondsSinceLastEventType(.combinedSessionState, eventType: anyInput)
        if seconds.isFinite && seconds >= 0 { return seconds }
        let hid = CGEventSource.secondsSinceLastEventType(.hidSystemState, eventType: anyInput)
        return hid.isFinite && hid >= 0 ? hid : 0
    }

    // ---- permissions

    private static func automationGranted(for bundleID: String, ask: Bool) -> Bool {
        var address = AEAddressDesc()
        let bytes = Array(bundleID.utf8)
        let created: OSStatus = bytes.withUnsafeBytes { raw in
            AECreateDesc(typeApplicationBundleID, raw.baseAddress, raw.count, &address)
        }
        guard created == noErr else { return false }
        defer { _ = AEDisposeDesc(&address) }
        let status = AEDeterminePermissionToAutomateTarget(
            &address, AEEventClass(typeWildCard), AEEventID(typeWildCard), ask)
        return status == noErr
    }

    public func permissionsState() -> AutomationPermissionState {
        var targets: [String] = []
        if Self.automationGranted(for: "com.apple.Notes", ask: false) {
            targets.append("com.apple.Notes")
        }
        return AutomationPermissionState(accessibility: AXIsProcessTrusted(), automationTargets: targets)
    }

    /// `accessibility` or a bundle identifier (e.g. `com.apple.Notes`). Asks macOS once; the answer
    /// is whatever the system reports afterwards.
    public func requestPermission(_ target: String) throws -> AutomationPermissionState {
        if target == "accessibility" {
            let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
            _ = AXIsProcessTrustedWithOptions(options)
        } else if AutomationRules.isValidBundleID(target) {
            _ = Self.automationGranted(for: target, ask: true)
        } else {
            throw HelperError("invalid", "target must be `accessibility` or a bundle identifier")
        }
        return permissionsState()
    }

    // ---- read-only lists

    public func listApps() -> [AutomationAppInfo] {
        let fm = FileManager.default
        let roots = [
            "/Applications",
            "/System/Applications",
            "/System/Applications/Utilities",
            NSHomeDirectory() + "/Applications",
        ]
        let running = Set(NSWorkspace.shared.runningApplications.compactMap { $0.bundleIdentifier })
        var found: [String: AutomationAppInfo] = [:]
        for root in roots {
            guard let enumerator = fm.enumerator(atPath: root) else { continue }
            for case let path as String in enumerator {
                guard path.hasSuffix(".app") else { continue }
                let bundleParts = path.split(separator: "/").filter { $0.hasSuffix(".app") }
                guard bundleParts.count == 1 else { continue }
                let url = URL(fileURLWithPath: root).appendingPathComponent(path)
                guard let bundle = Bundle(url: url), let id = bundle.bundleIdentifier,
                      AutomationRules.isValidBundleID(id) else { continue }
                let rawName = (bundle.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String)
                    ?? (bundle.object(forInfoDictionaryKey: "CFBundleName") as? String)
                    ?? url.deletingPathExtension().lastPathComponent
                let name = String(rawName.prefix(200))
                if found[id] == nil {
                    found[id] = AutomationAppInfo(bundleID: id, name: name, running: running.contains(id))
                }
                if found.count >= 400 { break }
            }
        }
        return found.values.sorted {
            $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending
        }
    }

    public func listShortcuts() throws -> [AutomationShortcutInfo] {
        let output = try Self.runShortcutsCommand(
            ["list"], input: nil, timeout: Self.shortcutListTimeout)
        guard output.exitCode == 0 else {
            throw HelperError("unavailable", "the Shortcuts app did not list shortcuts")
        }
        let names = output.stdout
            .split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
            .prefix(400)
        return names.map { AutomationShortcutInfo(name: $0) }
    }

    // ---- the three allowlisted actions

    /// Open an installed app by bundle id without bringing it to the front.
    @MainActor
    public func openApp(bundleID: String, activate: Bool) async throws -> AutomationOpenAppReply {
        guard AutomationRules.isValidBundleID(bundleID) else {
            throw HelperError("invalid", "bundle_id is not a bundle identifier")
        }
        guard !activate else {
            throw HelperError("invalid", "apps are opened without activating them")
        }
        guard let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundleID) else {
            throw HelperError("not_found", "no installed app has bundle id \(bundleID)")
        }
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = false
        configuration.addsToRecentItems = false
        let name: String = await withCheckedContinuation { continuation in
            NSWorkspace.shared.openApplication(at: url, configuration: configuration) { app, _ in
                continuation.resume(returning: app?.localizedName ?? url.deletingPathExtension().lastPathComponent)
            }
        }
        return AutomationOpenAppReply(opened: true, bundleID: bundleID, name: name, activated: false)
    }

    /// Create a note in Notes with the fixed template. Runs on the main actor because NSAppleScript
    /// is not thread-safe.
    @MainActor
    public func createNote(title: String, body: String) async throws -> AutomationNoteReply {
        guard AutomationRules.isValidNoteTitle(title) else {
            throw HelperError("invalid", "title must be 1..=200 characters without control characters")
        }
        guard AutomationRules.isValidNoteBody(body) else {
            throw HelperError("invalid", "body must be at most 10000 characters")
        }
        let script = AutomationRules.noteScript(title: title, body: body)
        var errorInfo: NSDictionary?
        guard let appleScript = NSAppleScript(source: script) else {
            throw HelperError("error", "could not build the note template")
        }
        let result = appleScript.executeAndReturnError(&errorInfo)
        if let errorInfo {
            let number = errorInfo["NSAppleScriptErrorNumber"] as? Int ?? 0
            let message = errorInfo["NSAppleScriptErrorMessage"] as? String ?? "Notes refused the note"
            if number == -1743 || number == -1744 || number == -600 || number == -1712 {
                throw HelperError("permission_denied", message)
            }
            throw HelperError("error", message)
        }
        let noteID = result.stringValue ?? ""
        return AutomationNoteReply(noteID: noteID, title: title)
    }

    /// Run one named Shortcut with optional text input (stdin through a temporary file).
    public func runShortcut(name: String, input: String?,
                            timeout: TimeInterval = AutomationEngine.shortcutTimeout) throws -> AutomationShortcutReply {
        guard AutomationRules.isValidShortcutName(name) else {
            throw HelperError("invalid", "name must be 1..=128 characters without control characters")
        }
        guard AutomationRules.isValidShortcutInput(input) else {
            throw HelperError("invalid", "input must be at most 4000 characters")
        }
        let output = try Self.runShortcutsCommand(
            ["run", name], input: input, timeout: Self.shortcutRunTimeout(timeout))
        if output.exitCode != 0 {
            let lowered = output.stderr.lowercased()
            if lowered.contains("couldn't find") || lowered.contains("could not find")
                || lowered.contains("no shortcut") || lowered.contains("not found") {
                throw HelperError("not_found", "no shortcut named \(name)")
            }
            throw HelperError("error", "the shortcut failed (exit \(output.exitCode)): \(output.stderr.prefix(300))")
        }
        return AutomationShortcutReply(ran: true, name: name, exitCode: output.exitCode)
    }

    private struct CommandOutput {
        var exitCode: Int
        var stdout: String
        var stderr: String
    }

    private static func runShortcutsCommand(
        _ arguments: [String], input: String?, timeout: TimeInterval
    ) throws -> CommandOutput {
        let executable = URL(fileURLWithPath: "/usr/bin/shortcuts")
        guard FileManager.default.isExecutableFile(atPath: executable.path) else {
            throw HelperError("unavailable", "the shortcuts command is not available")
        }
        let process = Process()
        process.executableURL = executable
        process.arguments = arguments
        let outPipe = Pipe()
        let errPipe = Pipe()
        process.standardOutput = outPipe
        process.standardError = errPipe
        var inputURL: URL?
        var inputHandle: FileHandle?
        defer {
            try? inputHandle?.close()
            if let inputURL { try? FileManager.default.removeItem(at: inputURL) }
        }
        if let input {
            let url = FileManager.default.temporaryDirectory
                .appendingPathComponent("lain-helper-shortcut-\(UUID().uuidString).txt")
            try input.write(to: url, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
            inputURL = url
            let handle = try FileHandle(forReadingFrom: url)
            inputHandle = handle
            process.standardInput = handle
        } else {
            process.standardInput = FileHandle.nullDevice
        }
        do {
            try process.run()
        } catch {
            throw HelperError("unavailable", "could not start the shortcuts command")
        }
        // Close the parent's copies of the write ends so both pipes reach EOF as soon as the
        // child (and anything it spawned) exits.
        try? outPipe.fileHandleForWriting.close()
        try? errPipe.fileHandleForWriting.close()

        // Drain stdout and stderr concurrently through bounded buffers. Reading sequentially
        // could deadlock when the child fills stderr while the parent waits for stdout EOF; the
        // readability handlers keep draining past the cap so the child never blocks on a write.
        let outCapture = CappedPipeCapture(limit: commandOutputLimit)
        let errCapture = CappedPipeCapture(limit: commandOutputLimit)
        let outRead = outPipe.fileHandleForReading
        let errRead = errPipe.fileHandleForReading
        outCapture.start(outRead)
        errCapture.start(errRead)

        // Enforce the execution timeout: SIGTERM, then SIGKILL if the child ignores it.
        let deadline = Date().addingTimeInterval(timeout)
        var timedOut = false
        while process.isRunning {
            if Date() >= deadline {
                timedOut = true
                process.terminate()
                break
            }
            Thread.sleep(forTimeInterval: 0.02)
        }
        if timedOut {
            // Keep the stop short: the core waits only a few seconds past the limit.
            let grace = Date().addingTimeInterval(1.0)
            while process.isRunning && Date() < grace {
                Thread.sleep(forTimeInterval: 0.02)
            }
            if process.isRunning {
                kill(process.processIdentifier, SIGKILL)
            }
        }
        process.waitUntilExit()
        // Give the readers a moment to reach EOF and flush what they read, then detach them.
        outCapture.waitForEnd(timeout: timedOut ? 0.3 : 2.0)
        errCapture.waitForEnd(timeout: timedOut ? 0.3 : 2.0)
        outRead.readabilityHandler = nil
        errRead.readabilityHandler = nil
        if timedOut {
            throw HelperError(
                "timeout",
                "the shortcut did not finish within \(Int(timeout)) seconds and was stopped; it may have done part of its work")
        }
        let outData = outCapture.data()
        let errData = errCapture.data()
        return CommandOutput(
            exitCode: Int(process.terminationStatus),
            stdout: String(decoding: outData, as: UTF8.self),
            stderr: String(decoding: errData, as: UTF8.self))
    }
}

/// Thread-safe, size-bounded capture of one pipe's output. The pipe keeps being read after the
/// cap is reached (excess bytes are dropped) so the child process can never block on a full pipe.
private final class CappedPipeCapture: @unchecked Sendable {
    private let lock = NSLock()
    private let limit: Int
    private let finished = DispatchSemaphore(value: 0)
    private var buffer = Data()
    private var didFinish = false

    init(limit: Int) {
        self.limit = limit
        buffer.reserveCapacity(min(limit, 4096))
    }

    func start(_ handle: FileHandle) {
        handle.readabilityHandler = { [self] fileHandle in
            let chunk = fileHandle.availableData
            if chunk.isEmpty {
                fileHandle.readabilityHandler = nil
                self.markFinished()
            } else {
                self.append(chunk)
            }
        }
    }

    private func append(_ chunk: Data) {
        lock.lock()
        defer { lock.unlock() }
        guard !didFinish else { return }
        let room = limit - buffer.count
        if room > 0 {
            buffer.append(chunk.prefix(room))
        }
    }

    private func markFinished() {
        lock.lock()
        let first = !didFinish
        didFinish = true
        lock.unlock()
        if first { finished.signal() }
    }

    /// Wait until the pipe reaches EOF (at most `timeout` seconds).
    func waitForEnd(timeout: TimeInterval) {
        _ = finished.wait(timeout: .now() + timeout)
    }

    func data() -> Data {
        lock.lock()
        defer { lock.unlock() }
        return buffer
    }
}
