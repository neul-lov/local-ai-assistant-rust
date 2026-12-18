import AppKit
import Carbon.HIToolbox
import Foundation
import LAICoreClient
import ServiceManagement

// MARK: - Sleep / wake

/// Forwards macOS sleep and wake to the core (`system.power`): running generations are
/// cancelled before sleep, new ones are refused until wake, and the core re-checks its engine
/// after wake. The connection supervisor reconnects by itself if the socket dropped meanwhile.
@MainActor
public final class PowerMonitor {
    private var tokens: [NSObjectProtocol] = []
    private let handler: (PowerEvent) async -> Void

    public init(center: NotificationCenter = NSWorkspace.shared.notificationCenter, handler: @escaping (PowerEvent) async -> Void) {
        self.handler = handler
        self.center = center
        tokens.append(center.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.fire(.sleep) }
        })
        tokens.append(center.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.fire(.wake) }
        })
    }

    private let center: NotificationCenter

    private func fire(_ event: PowerEvent) {
        Task { await handler(event) }
    }

    public func invalidate() {
        for token in tokens { center.removeObserver(token) }
        tokens.removeAll()
    }
}

// MARK: - Global hotkeys

/// A shortcut as stored in the `ui.chat_hotkey` / `ui.dashboard_hotkey` settings,
/// e.g. `control+option+space`.
public struct HotKeySpec: Equatable, Sendable {
    public var keyCode: UInt32
    public var modifiers: UInt32
    public var display: String

    private static let keys: [String: (UInt32, String)] = [
        "space": (UInt32(kVK_Space), "Space"),
        "d": (UInt32(kVK_ANSI_D), "D"),
        "l": (UInt32(kVK_ANSI_L), "L"),
        "return": (UInt32(kVK_Return), "↩"),
    ]
    private static let mods: [String: (UInt32, String)] = [
        "control": (UInt32(controlKey), "⌃"),
        "option": (UInt32(optionKey), "⌥"),
        "shift": (UInt32(shiftKey), "⇧"),
        "command": (UInt32(cmdKey), "⌘"),
    ]

    /// `nil` for `off` or anything unparseable.
    public init?(_ text: String) {
        let parts = text.lowercased().split(separator: "+").map(String.init)
        guard let keyName = parts.last, let key = Self.keys[keyName], parts.count >= 2 else { return nil }
        var modifiers: UInt32 = 0
        var symbols = ""
        for name in ["control", "option", "shift", "command"] where parts.dropLast().contains(name) {
            modifiers |= Self.mods[name]!.0
            symbols += Self.mods[name]!.1
        }
        guard parts.dropLast().allSatisfy({ Self.mods[$0] != nil }), modifiers != 0 else { return nil }
        keyCode = key.0
        self.modifiers = modifiers
        display = symbols + key.1
    }
}

/// System-wide hotkeys through Carbon `RegisterEventHotKey` (no accessibility permission needed).
@MainActor
public final class HotKeyCenter {
    public static let shared = HotKeyCenter()
    private var refs: [UInt32: EventHotKeyRef] = [:]
    private var actions: [UInt32: () -> Void] = [:]
    private var specs: [UInt32: HotKeySpec] = [:]
    private var handlerInstalled = false
    private static let signature: OSType = 0x4C41_4941  // 'LAIA'

    /// Registers (or replaces) hotkey `id`. Returns false if the system refused it (already taken).
    @discardableResult
    public func register(id: UInt32, spec: HotKeySpec?, action: @escaping () -> Void) -> Bool {
        unregister(id: id)
        guard let spec else { return true }
        installHandler()
        var ref: EventHotKeyRef?
        let hotKeyID = EventHotKeyID(signature: Self.signature, id: id)
        let status = RegisterEventHotKey(spec.keyCode, spec.modifiers, hotKeyID, GetEventDispatcherTarget(), 0, &ref)
        guard status == noErr, let ref else { return false }
        refs[id] = ref
        actions[id] = action
        specs[id] = spec
        return true
    }

    public func unregister(id: UInt32) {
        if let ref = refs.removeValue(forKey: id) { UnregisterEventHotKey(ref) }
        actions.removeValue(forKey: id)
        specs.removeValue(forKey: id)
    }

    public func registered(id: UInt32) -> HotKeySpec? { specs[id] }

    /// Runs the action for `id` as if the key was pressed.
    public func trigger(id: UInt32) { actions[id]?() }

    private func installHandler() {
        guard !handlerInstalled else { return }
        handlerInstalled = true
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        InstallEventHandler(GetEventDispatcherTarget(), { _, event, _ -> OSStatus in
            var hotKeyID = EventHotKeyID()
            let status = GetEventParameter(
                event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID), nil,
                MemoryLayout<EventHotKeyID>.size, nil, &hotKeyID
            )
            guard status == noErr else { return status }
            let id = hotKeyID.id
            MainActor.assumeIsolated { HotKeyCenter.shared.trigger(id: id) }
            return noErr
        }, 1, &spec, nil, nil)
    }
}

// MARK: - Appearance

public enum AppearanceSetting: String, CaseIterable, Sendable {
    case system, light, dark

    public var nsAppearance: NSAppearance? {
        switch self {
        case .system: nil
        case .light: NSAppearance(named: .aqua)
        case .dark: NSAppearance(named: .darkAqua)
        }
    }
}

// MARK: - Launch at login

/// `SMAppService.mainApp` works when the app runs from a signed .app bundle (scripts/build_app.sh).
@MainActor
public enum LoginItem {
    public static var isBundled: Bool { Bundle.main.bundleURL.pathExtension == "app" }

    public static var status: String {
        guard isBundled else { return "Available when running the installed app bundle" }
        switch SMAppService.mainApp.status {
        case .enabled: return "Enabled"
        case .notRegistered: return "Off"
        case .requiresApproval: return "Waiting for approval in System Settings › General › Login Items"
        case .notFound: return "App bundle not found by the system"
        @unknown default: return "Unknown"
        }
    }

    public static var isEnabled: Bool { isBundled && SMAppService.mainApp.status == .enabled }

    public static func set(enabled: Bool) throws {
        guard isBundled else { return }
        if enabled { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
    }
}

// MARK: - Formatting

public enum Bytes {
    public static func format(_ bytes: Int?) -> String {
        guard let bytes else { return "–" }
        return ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .decimal)
    }
}
