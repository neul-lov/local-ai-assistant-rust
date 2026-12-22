import AppKit
import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Owns everything that must outlive windows: the app state (and through it the core
/// connection supervisor), power and hotkey hooks, and the floating windows. Closing the chat
/// popover, panel, dashboard or settings window never stops the connection or a loaded model.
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
                self?.windows.toggleChatPanel()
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

/// The floating chat panel (global hotkey), the dashboard and the settings window.
@MainActor
final class WindowManager {
    private let state: AppState
    private var panel: NSPanel?
    private var dashboard: NSWindow?
    private var settings: NSWindow?
    private var agents: NSWindow?
    private var memory: NSWindow?
    private var account: NSWindow?

    init(state: AppState) {
        self.state = state
        followLanguage()
        followAccountRequests()
    }

    /// Opens the sign-in box when a chat asks for one.
    private func followAccountRequests() {
        withObservationTracking { _ = state.accountRequest } onChange: { [weak self] in
            Task { @MainActor in
                self?.showAccountRequest()
                self?.followAccountRequests()
            }
        }
    }

    private func showAccountRequest() {
        guard let request = state.accountRequest else { return }
        account?.close()
        let window = makeWindow(title: L("Connect an account"),
                                root: ConnectAccountView(state: state, request: request) { [weak self] in self?.account?.close() },
                                size: NSSize(width: 440, height: 300))
        window.styleMask = [.titled, .closable]
        window.level = .floating // a second step must not end up behind other windows
        NotificationCenter.default.addObserver(forName: NSWindow.willCloseNotification, object: window, queue: .main) { [state] _ in
            Task { @MainActor in await state.closeSignInBox() }
        }
        account = window
        present(window)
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
        account?.title = L("Connect an account")
    }

    func toggleChatPanel() {
        if let panel, panel.isVisible, panel.isKeyWindow {
            panel.orderOut(nil)
            return
        }
        let panel = self.panel ?? makePanel()
        self.panel = panel
        NSApp.activate()
        panel.center()
        panel.makeKeyAndOrderFront(nil)
    }

    private func makePanel() -> NSPanel {
        let panel = NSPanel(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 540),
            styleMask: [.titled, .closable, .resizable, .fullSizeContentView, .nonactivatingPanel],
            backing: .buffered, defer: false
        )
        panel.title = "Local AI Assistant"
        panel.titlebarAppearsTransparent = true
        panel.isFloatingPanel = true
        panel.level = .floating
        panel.hidesOnDeactivate = false
        panel.isReleasedWhenClosed = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.contentViewController = NSHostingController(rootView: ChatView(
            state: state,
            openDashboard: { [weak self] in self?.showDashboard() },
            openSettings: { [weak self] in self?.showSettings() },
            openAgents: { [weak self] in self?.showAgents() },
            openMemory: { [weak self] in self?.showMemory() }
        ))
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
        MainActor.assumeIsolated { controller.start() }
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

@main
struct LocalAIAssistantApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        MenuBarExtra {
            MenuBarContent(controller: delegate.controller)
        } label: {
            MenuBarLabel(state: delegate.controller.state)
        }
        .menuBarExtraStyle(.window)
    }
}

struct MenuBarLabel: View {
    let state: AppState

    var body: some View {
        let generating = state.isGenerating || state.modelStatus?.state == .generating
        Image(systemName: !state.phase.isConnected ? "brain" : generating ? "brain.filled.head.profile" : "brain.head.profile")
            .accessibilityLabel("Local AI Assistant")
    }
}

struct MenuBarContent: View {
    let controller: AppController

    var body: some View {
        VStack(spacing: 0) {
            ChatView(
                state: controller.state,
                openDashboard: { controller.windows.showDashboard() },
                openSettings: { controller.windows.showSettings() },
                openAgents: { controller.windows.showAgents() },
                openMemory: { controller.windows.showMemory() }
            )
            .frame(width: 400, height: 520)
            Divider()
            HStack {
                Text(controller.state.phase.label).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                Spacer()
                AppearanceMenu(state: controller.state)
                Button(L("Quit")) { NSApp.terminate(nil) }.buttonStyle(.borderless).font(.caption)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
        }
    }
}

/// Light / Dark / System from the menu bar popover, next to Quit.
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
