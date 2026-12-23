import AppKit
import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Owns everything that must outlive windows: the app state (and through it the core
/// connection supervisor), power and hotkey hooks, and the windows. Closing the chat
/// panel, dashboard or settings window never stops the connection or a loaded model.
@MainActor
final class AppController {
    static let chatHotKeyID: UInt32 = 1
    static let dashboardHotKeyID: UInt32 = 2
    static let startCoreDefaultsKey = "startCoreWithApp"

    let state: AppState
    let windows: WindowManager
    private var power: PowerMonitor?

    init() {
        let defaults = UserDefaults.standard
        let autoLaunch = defaults.object(forKey: Self.startCoreDefaultsKey) as? Bool ?? true
        // Packaged app: the LaunchAgent owns the core. Development: the app launches it.
        let mode = CoreLaunchMode.detect()
        state = AppState(options: CoreConnection.Options(autoLaunch: autoLaunch, launchMode: mode))
        windows = WindowManager(state: state)
    }

    func start() {
        // The last appearance choice, before the core answers (AppState keeps it in step after).
        state.appearance.apply()
        state.notifier = SystemUserNotifier.makeIfAvailable()
        state.start()
        power = PowerMonitor { [state] event in await state.power(event) }
        state.onSettingChange { [weak self] key, value in self?.apply(setting: key, value: value) }
        // Defaults until the core's settings arrive.
        apply(setting: "ui.chat_hotkey", value: .string("control+option+space"))
        apply(setting: "ui.dashboard_hotkey", value: .string("control+option+d"))
    }

    private func apply(setting key: String, value: JSONValue) {
        switch key {
        case "ui.chat_hotkey":
            HotKeyCenter.shared.register(id: Self.chatHotKeyID, spec: HotKeySpec(value.stringValue ?? "off")) { [weak self] in
                self?.windows.toggleChat()
            }
        case "ui.dashboard_hotkey":
            HotKeyCenter.shared.register(id: Self.dashboardHotKeyID, spec: HotKeySpec(value.stringValue ?? "off")) { [weak self] in
                self?.windows.showDashboard()
            }
        case "ui.start_core_with_app":
            UserDefaults.standard.set(value.boolValue ?? true, forKey: Self.startCoreDefaultsKey)
        default:
            break
        }
    }

    func quit() async {
        power?.invalidate()
        HotKeyCenter.shared.unregister(id: Self.chatHotKeyID)
        HotKeyCenter.shared.unregister(id: Self.dashboardHotKeyID)
        // In packaged mode nothing was launched by the app, so this only disconnects: the core
        // keeps running under launchd (agent tasks, schedules) until logout or until the user
        // turns it off.
        await state.shutdown(terminateLaunchedCore: true)
    }
}

/// The menu bar icon with its chat panel (also on the global hotkey), the dashboard and the other windows.
@MainActor
final class WindowManager {
    private let state: AppState
    private(set) var panel: NSPanel?
    private(set) var status: NSStatusItem?
    private var dashboard: NSWindow?
    private var settings: NSWindow?
    private var agents: NSWindow?
    private var memory: NSWindow?

    init(state: AppState) {
        self.state = state
        followLanguage()
        followSignIn()
    }

    /// The chat comes forward when its sign-in box needs the user. It does not take the keyboard
    /// from another app.
    private func followSignIn() {
        withObservationTracking {
            _ = state.accountRequest
            _ = state.logins?.window?.step
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                self.followSignIn()
                guard self.state.accountRequest != nil, self.state.boxSignIn != nil,
                      let step = self.state.logins?.window?.step, step != "working" else { return }
                self.panel?.orderFrontRegardless()
                self.chatShown(true)
            }
        }
    }

    // MARK: menu bar icon

    /// The icon toggles the chat. (A `MenuBarExtra` popover closes as soon as another window, even
    /// one of this app, is used.)
    func addStatusItem() {
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        item.button?.target = self
        item.button?.action = #selector(iconClicked)
        status = item
        followIcon()
    }

    @objc private func iconClicked() { toggleChat(under: status?.button?.window?.frame) }

    func showChatUnderIcon() { showChat(under: status?.button?.window?.frame) }

    private func followIcon() {
        let symbol = withObservationTracking { Self.icon(state) } onChange: { [weak self] in
            Task { @MainActor in self?.followIcon() }
        }
        status?.button?.image = NSImage(systemSymbolName: symbol, accessibilityDescription: "Local AI Assistant")
    }

    private static func icon(_ state: AppState) -> String {
        let generating = state.isGenerating || state.modelStatus?.state == .generating
        return !state.phase.isConnected ? "brain" : generating ? "brain.filled.head.profile" : "brain.head.profile"
    }

    /// Renames the open windows when the app's language changes.
    private func followLanguage() {
        withObservationTracking { _ = Localization.shared.setting } onChange: { [weak self] in
            Task { @MainActor in
                self?.retitle()
                self?.followLanguage()
            }
        }
    }

    private func retitle() {
        dashboard?.title = L("Task Dashboard")
        settings?.title = L("Settings")
        agents?.title = L("Agent Tasks")
        memory?.title = L("Long-term Memory")
    }

    /// Shows the chat, or hides it when it is already in front. It stays open until then, whatever
    /// else is used. From the hotkey (no `icon`) it is centered and floats above other apps.
    func toggleChat(under icon: NSRect? = nil) {
        if let panel, panel.isKeyWindow, Self.isInFront(panel) {
            panel.orderOut(nil)
            chatShown(false)
        } else {
            showChat(under: icon)
        }
    }

    func showChat(under icon: NSRect? = nil) {
        let panel = self.panel ?? makePanel()
        self.panel = panel
        if !panel.isVisible || panel.screen == nil {
            panel.level = icon == nil ? .floating : .normal
            if let icon, let screen = NSScreen.screens.first(where: { $0.frame.intersects(icon) })?.visibleFrame {
                let x = min(max(icon.midX - panel.frame.width / 2, screen.minX + 8), screen.maxX - panel.frame.width - 8)
                panel.setFrameTopLeftPoint(NSPoint(x: x, y: min(icon.minY, screen.maxY) - 6))
            } else {
                panel.center()
            }
        }
        present(panel)
        chatShown(true)
    }

    /// The core keeps its tiny model warm only while the chat is open.
    private func chatShown(_ open: Bool) {
        Task { [state] in await state.setChatOpen(open) }
    }

    /// Whether the user sees all of the window: it can be the key window behind another app's.
    static func isInFront(_ window: NSWindow) -> Bool {
        guard window.isVisible, window.isOnActiveSpace, let main = NSScreen.screens.first else { return false }
        let frame = window.frame
        let shown = CGRect(x: frame.minX, y: main.frame.maxY - frame.maxY, width: frame.width, height: frame.height)
        let above = CGWindowListCopyWindowInfo([.optionOnScreenAboveWindow, .excludeDesktopElements], CGWindowID(window.windowNumber))
        return !(above as? [[String: Any]] ?? []).contains { other in
            guard other[kCGWindowLayer as String] as? Int == 0, let bounds = other[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: bounds) else { return false }
            return rect.intersects(shown)
        }
    }

    private func makePanel() -> NSPanel {
        let panel = NSPanel(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 580),
            styleMask: [.titled, .closable, .resizable, .fullSizeContentView, .nonactivatingPanel],
            backing: .buffered, defer: false
        )
        panel.title = "Local AI Assistant"
        panel.titlebarAppearsTransparent = true
        panel.hidesOnDeactivate = false
        panel.isReleasedWhenClosed = false
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]
        panel.contentViewController = NSHostingController(rootView: ChatPanelContent(state: state, windows: self))
        panel.setContentSize(NSSize(width: 420, height: 580))
        NotificationCenter.default.addObserver(forName: NSWindow.willCloseNotification, object: panel, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.chatShown(false) }
        }
        return panel
    }

    func showDashboard() {
        let window = dashboard ?? makeWindow(title: L("Task Dashboard"), root: DashboardView(state: state), size: NSSize(width: 560, height: 680))
        dashboard = window
        present(window)
    }

    func showSettings() {
        let window = settings ?? makeWindow(title: L("Settings"), root: SettingsView(state: state), size: NSSize(width: 620, height: 520))
        settings = window
        present(window)
    }

    func showAgents() {
        let window = agents ?? makeWindow(title: L("Agent Tasks"), root: AgentView(state: state), size: NSSize(width: 760, height: 560))
        agents = window
        present(window)
    }

    func showMemory() {
        let window = memory ?? makeWindow(title: L("Long-term Memory"), root: MemoryView(state: state), size: NSSize(width: 780, height: 580))
        memory = window
        present(window)
    }

    private func makeWindow<V: View>(title: String, root: V, size: NSSize) -> NSWindow {
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered, defer: false
        )
        window.title = title
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: root)
        window.setContentSize(size)
        window.center()
        return window
    }

    private func present(_ window: NSWindow) {
        NSApp.activate()
        window.makeKeyAndOrderFront(nil)
        // macOS activates the app later or not at all, and the line above then leaves the window
        // behind the one of the app in front.
        window.orderFrontRegardless()
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    @MainActor let controller = AppController()
    private var signalSources: [DispatchSourceSignal] = []
    private var quitting = false
    private var shutdownDone = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Menu bar only: no Dock icon, no main window.
        NSApp.setActivationPolicy(.accessory)
        MainActor.assumeIsolated {
            controller.start()
            controller.windows.addStatusItem()
            NSApp.mainMenu = makeMainMenu(settings: self, #selector(openSettings))
        }
        // SIGTERM/SIGINT go through the normal terminate path so a core we launched is stopped gracefully.
        for sig in [SIGTERM, SIGINT] {
            signal(sig, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: sig, queue: .main)
            // Not NSApp.terminate here: its terminate-later wait cannot run main-actor work from
            // inside a main-queue callout. Shut down first, then terminate immediately.
            source.setEventHandler { [weak self] in
                MainActor.assumeIsolated { self?.shutDownThenTerminate() }
            }
            source.resume()
            signalSources.append(source)
        }
    }

    /// The app was opened (Dock, Launchpad, Finder, Spotlight) while it runs. It has no main window:
    /// show the chat.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        MainActor.assumeIsolated { controller.windows.showChatUnderIcon() }
        return false
    }

    @MainActor @objc private func openSettings() { controller.windows.showSettings() }

    /// Closing the last window must not quit a menu bar app.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    @MainActor private func shutDownThenTerminate() {
        guard !quitting else { return }
        quitting = true
        Task { @MainActor in
            await controller.quit()
            shutdownDone = true
            NSApp.terminate(nil)
        }
    }

    /// Quit from the menu, logout or restart: stop the core this app launched (gracefully), then exit.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if shutdownDone { return .terminateNow }
        guard !quitting else { return .terminateLater }
        quitting = true
        Task { @MainActor in
            await controller.quit()
            shutdownDone = true
            NSApp.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }
}

/// The windows and the menu bar icon are AppKit's (`WindowManager`), so there is no SwiftUI scene.
@main
enum LocalAIAssistantApp {
    @MainActor static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate // weak: `delegate` lives until `run` returns
        app.run()
        withExtendedLifetime(delegate) {}
    }
}

/// An accessory app shows no menu bar, but its shortcuts (copy, paste, close, settings) come from here.
@MainActor
func makeMainMenu(settings target: AnyObject, _ action: Selector) -> NSMenu {
    let main = NSMenu()
    func add(_ title: String, _ items: [(String, Selector?, String)]) -> NSMenu {
        let menu = NSMenu(title: title)
        for (name, action, key) in items { menu.addItem(withTitle: name, action: action, keyEquivalent: key) }
        let item = NSMenuItem(title: title, action: nil, keyEquivalent: "")
        item.submenu = menu
        main.addItem(item)
        return menu
    }
    let app = add("Local AI Assistant", [(L("Settings"), action, ","), (L("Quit"), #selector(NSApplication.terminate(_:)), "q")])
    app.items.first?.target = target
    _ = add("Edit", [
        ("Undo", Selector(("undo:")), "z"), ("Redo", Selector(("redo:")), "Z"),
        ("Cut", #selector(NSText.cut(_:)), "x"), ("Copy", #selector(NSText.copy(_:)), "c"),
        ("Paste", #selector(NSText.paste(_:)), "v"), ("Select All", #selector(NSText.selectAll(_:)), "a"),
    ])
    _ = add("Window", [("Close", #selector(NSWindow.performClose(_:)), "w"), ("Minimize", #selector(NSWindow.performMiniaturize(_:)), "m")])
    return main
}

struct ChatPanelContent: View {
    let state: AppState
    let windows: WindowManager

    var body: some View {
        VStack(spacing: 0) {
            ChatView(
                state: state,
                openDashboard: { windows.showDashboard() },
                openSettings: { windows.showSettings() },
                openAgents: { windows.showAgents() },
                openMemory: { windows.showMemory() }
            )
            Divider()
            HStack {
                Text(state.phase.label).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                Spacer()
                AppearanceMenu(state: state)
                Button(L("Quit")) { NSApp.terminate(nil) }.buttonStyle(.borderless).font(.caption)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
        }
    }
}

/// Light / Dark / System from the chat panel, next to Quit.
struct AppearanceMenu: View {
    @Bindable var state: AppState

    var body: some View {
        Menu {
            Picker(L("Appearance"), selection: Binding(
                get: { state.appearance },
                set: { choice in Task { await state.setAppearance(choice) } }
            )) {
                ForEach(AppearanceSetting.allCases, id: \.self) { choice in
                    Label(choice.label, systemImage: choice.symbol).tag(choice)
                }
            }
            .pickerStyle(.inline)
        } label: {
            Image(systemName: state.appearance.symbol)
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .help(L("Appearance: \(state.appearance.label)"))
        .accessibilityLabel(L("Appearance"))
    }
}
