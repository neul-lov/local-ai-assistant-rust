import AppKit
import LAIAssistantKit
import LAICoreClient
import SwiftUI
import UniformTypeIdentifiers

/// Settings window. Every value lives in the core's settings store (`settings.get` /
/// `settings.update`), so the core validates it and it survives app restarts.
struct SettingsView: View {
    @Bindable var state: AppState

    var body: some View {
        // Appearance works without the core; every other tab edits the core's settings.
        let offline = !state.phase.isConnected
        TabView {
            AppearanceTab(state: state).tabItem { Label(L("Appearance"), systemImage: "circle.lefthalf.filled") }
            ModelSettingsTab(state: state).disabled(offline).tabItem { Label(L("Model"), systemImage: "cpu") }
            ToolsTab(state: state).disabled(offline).tabItem { Label(L("Tools"), systemImage: "wrench.and.screwdriver") }
            ScreenPrivacyTab(state: state).disabled(offline).tabItem { Label(L("Screen privacy"), systemImage: "eye.slash") }
            AccountsTab(state: state).disabled(offline).tabItem { Label(L("Accounts"), systemImage: "person.crop.circle") }
            PermissionsTab(state: state).disabled(offline).tabItem { Label(L("Permissions"), systemImage: "hand.raised") }
            ResourcesTab(state: state).disabled(offline).tabItem { Label(L("Resources"), systemImage: "memorychip") }
            MemoryTab(state: state).disabled(offline).tabItem { Label(L("Memory"), systemImage: "brain") }
            ScheduledTasksTab(state: state).disabled(offline).tabItem { Label(L("Scheduled"), systemImage: "calendar.badge.clock") }
            AutomationTab(state: state).disabled(offline).tabItem { Label(L("Automation"), systemImage: "gearshape.2") }
            StartupTab(state: state).disabled(offline).tabItem { Label(L("Startup"), systemImage: "power") }
        }
        .frame(width: 720, height: 540)
        .overlay(alignment: .bottom) {
            if let error = state.lastError {
                ErrorBanner(message: error) { state.clearError() }
            }
        }
        .task { await state.refreshAll() }
    }
}

// MARK: - setting controls

private struct SettingHelp: View {
    let state: AppState
    let key: String
    var body: some View {
        if let text = state.settingDefinitions[key]?.description {
            Text(settingText(key, text)).font(.caption).foregroundStyle(.secondary)
        }
    }
}

struct SettingToggle: View {
    let state: AppState
    let key: String
    let title: String

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Toggle(title, isOn: Binding(
                get: { state.setting(key)?.boolValue ?? false },
                set: { value in Task { await state.updateSettings([key: .bool(value)]) } }
            ))
            SettingHelp(state: state, key: key)
        }
    }
}

struct SettingInt: View {
    let state: AppState
    let key: String
    let title: String
    let range: ClosedRange<Int>
    var step: Int = 1
    var unit: String = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Stepper(value: Binding(
                get: { state.setting(key)?.intValue ?? range.lowerBound },
                set: { value in Task { await state.updateSettings([key: .number(Double(value))]) } }
            ), in: range, step: step) {
                LabeledContent(title, value: "\(state.setting(key)?.intValue ?? range.lowerBound)\(unit)")
            }
            SettingHelp(state: state, key: key)
        }
    }
}

struct SettingDouble: View {
    let state: AppState
    let key: String
    let title: String
    let range: ClosedRange<Double>
    let step: Double
    @State private var draft: Double?

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            LabeledContent(title, value: String(format: "%.2f", draft ?? state.setting(key)?.doubleValue ?? range.lowerBound))
            Slider(value: Binding(
                get: { draft ?? state.setting(key)?.doubleValue ?? range.lowerBound },
                set: { draft = ($0 / step).rounded() * step }
            ), in: range, step: step) { editing in
                if !editing, let value = draft {
                    Task {
                        await state.updateSettings([key: .number(value)])
                        draft = nil
                    }
                }
            }
            SettingHelp(state: state, key: key)
        }
    }
}

struct SettingChoice: View {
    let state: AppState
    let key: String
    let title: String
    let options: [(value: String, label: String)]

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Picker(title, selection: Binding(
                get: { state.setting(key)?.stringValue ?? options.first?.value ?? "" },
                set: { value in Task { await state.updateSettings([key: .string(value)]) } }
            )) {
                ForEach(options, id: \.value) { Text($0.label).tag($0.value) }
            }
            SettingHelp(state: state, key: key)
        }
    }
}

// MARK: - tabs

/// What the assistant may use while chatting: web search, apps, and (off by default) control of
/// other apps' windows through Accessibility.
struct ToolsTab: View {
    @Bindable var state: AppState
    @State private var braveKey = ""

    var body: some View {
        Form {
            Section(L("Tools in chat")) {
                SettingToggle(state: state, key: "chat.tools_enabled", title: L("Let the assistant use tools when a question needs them"))
                SettingInt(state: state, key: "chat.tools_max_steps", title: L("Tool steps per reply"), range: 1...20, unit: "")
                Text(L("Each step is shown in the chat. Anything that changes something on this Mac asks you first, in the chat."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section(L("Web search")) {
                SettingToggle(state: state, key: "web.search_enabled", title: L("Search the web and read pages"))
                Label(L("Search words and the pages read leave this Mac and go to the search provider and those sites."),
                      systemImage: "network")
                    .font(.caption).foregroundStyle(.secondary)
                SettingChoice(state: state, key: "web.search_provider", title: L("Provider"), options: [
                    ("auto", L("Automatic (Brave if a key is saved, else Wikipedia)")),
                    ("wikipedia", L("Wikipedia (no key needed)")),
                    ("brave", L("Brave Search (your API key)")),
                    ("searxng", L("SearXNG (your own instance)")),
                ])
                SettingChoice(state: state, key: "web.wikipedia_language", title: L("Wikipedia language"), options: [
                    ("ko", "한국어"), ("en", "English"), ("ja", "日本語"), ("zh", "中文"), ("de", "Deutsch"), ("fr", "Français"), ("es", "Español"),
                ])
                braveKeyRow
                SearxngField(state: state)
                if let status = state.webStatus {
                    LabeledContent(L("Searching with"), value: providerName(status.provider) + (status.enabled ? "" : " (" + L("off") + ")"))
                }
            }
            Section(L("Computer control")) {
                SettingToggle(state: state, key: "automation.ui_control_enabled",
                              title: L("Let the assistant read and operate app windows"))
                Text(L("Off by default. The assistant can then read a window's buttons and fields, click, type, press keys and scroll — only in the app you approve, each time it asks. Sending, deleting, buying or submitting always asks again. It never touches password fields, Terminal, System Settings, Keychain or password managers, or this app."))
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                let granted = state.automationStatus?.permissionState.accessibility ?? false
                HStack {
                    Image(systemName: granted ? "checkmark.circle.fill" : "exclamationmark.circle")
                        .foregroundStyle(granted ? Color.green : Color.caution)
                    Text(granted ? L("Accessibility is allowed for the helper") : L("Needs Accessibility permission for the helper"))
                        .help(accessibilityName)
                    Spacer()
                    if !granted {
                        Button(L("Request…")) { Task { _ = await state.requestAutomationPermission("accessibility") } }
                    }
                }
                .font(.callout)
                if NativePermission.accessibilityMoved {
                    Text(L("macOS lists this as System & App Protection Override and lets you choose single apps. The assistant can only operate the apps you chose there."))
                        .font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .formStyle(.grouped)
        .task {
            await state.refreshWebStatus()
            await state.refreshAutomation()
        }
        .onChange(of: state.setting("web.search_provider")) { Task { await state.refreshWebStatus() } }
        .onChange(of: state.setting("web.search_enabled")) { Task { await state.refreshWebStatus() } }
    }

    private var braveKeyRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                SecureField(L("Brave Search API key"), text: $braveKey)
                    .textContentType(.password)
                    .accessibilityIdentifier("web.braveKey")
                Button(L("Save")) {
                    let key = braveKey.trimmingCharacters(in: .whitespacesAndNewlines)
                    Task { if await state.setBraveKey(key) { braveKey = "" } }
                }
                .disabled(braveKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                if state.webStatus?.braveKeySaved == true {
                    Button(L("Remove"), role: .destructive) { Task { await state.setBraveKey(nil) } }
                }
            }
            Text(state.webStatus?.braveKeySaved == true
                 ? L("A key is saved in your Keychain.")
                 : L("Optional. Kept only in your Keychain, never shown again."))
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func providerName(_ id: String) -> String {
        switch id {
        case "brave": "Brave Search"
        case "searxng": "SearXNG"
        default: "Wikipedia"
        }
    }
}

private struct SearxngField: View {
    @Bindable var state: AppState
    @State private var draft: String?

    var body: some View {
        TextField(L("SearXNG URL (e.g. http://localhost:8888)"), text: Binding(
            get: { draft ?? state.setting("web.searxng_url")?.stringValue ?? "" },
            set: { draft = $0 }
        ))
        .onSubmit {
            guard let value = draft else { return }
            Task {
                await state.updateSettings(["web.searxng_url": .string(value.trimmingCharacters(in: .whitespaces))])
                draft = nil
                await state.refreshWebStatus()
            }
        }
    }
}

struct ModelSettingsTab: View {
    @Bindable var state: AppState
    @State private var estimate: MemoryEstimate?
    @State private var estimateFor: String?

    var body: some View {
        Form {
            RoutingSettings(state: state)
            Section(L("Models")) {
                ForEach(state.models) { model in
                    ModelRow(state: state, model: model, isLoaded: model.id == state.modelStatus?.model?.id) {
                        estimateFor = model.id
                        Task { estimate = await state.estimate(modelID: model.id, params: state.inferenceParamsFromSettings()) }
                    }
                }
                if let id = estimateFor, let estimate {
                    VStack(alignment: .leading) {
                        Text(L("Memory estimate for \(state.models.first { $0.id == id }?.displayName ?? id) with the settings below"))
                            .font(.caption).foregroundStyle(.secondary)
                        EstimateBreakdown(estimate: estimate)
                    }
                }
                HStack {
                    Button(L("Add model file or folder…"), action: pickCustom)
                    Button(L("Rescan")) { Task { await rescan() } }
                    Spacer()
                    if let dir = state.modelsDir {
                        Button(L("Open models folder")) { NSWorkspace.shared.open(URL(fileURLWithPath: dir)) }
                    }
                }
            }
            Section(L("Effort")) {
                SettingChoice(state: state, key: "inference.effort", title: L("How hard the model works"),
                              options: EffortLevel.allCases.map { ($0.rawValue, $0.label) })
            }
            Section(L("Inference (context length applies on the next load; sampling applies to the next reply)")) {
                SettingDouble(state: state, key: "inference.temperature", title: L("Temperature"), range: 0...2, step: 0.05)
                SettingDouble(state: state, key: "inference.top_p", title: L("Top-p"), range: 0.05...1, step: 0.05)
                SettingInt(state: state, key: "inference.top_k", title: L("Top-k"), range: 0...1000, step: 5)
                SettingInt(state: state, key: "inference.context_length", title: L("Context length"), range: 256...262_144, step: 1024, unit: L(" tokens"))
                SettingInt(state: state, key: "inference.max_response_length", title: L("Max tokens per reply"), range: 1...32_768, step: 128)
            }
            Section(L("llama.cpp engine (GGUF models, applies on the next load)")) {
                SettingInt(state: state, key: "inference.llama_cpp.gpu_layers", title: L("GPU layers (-1 = all, 0 = CPU only)"), range: -1...999)
                SettingInt(state: state, key: "inference.llama_cpp.batch_size", title: L("Batch size"), range: 32...4096, step: 32, unit: L(" tokens"))
                SettingInt(state: state, key: "inference.llama_cpp.threads", title: L("CPU threads (0 = automatic)"), range: 0...128)
                SettingToggle(state: state, key: "inference.llama_cpp.flash_attention", title: L("Flash attention"))
                SettingToggle(state: state, key: "inference.llama_cpp.use_mmap", title: L("Map weights from disk"))
                SettingDouble(state: state, key: "inference.llama_cpp.min_p", title: L("Min-p (0 = off)"), range: 0...1, step: 0.01)
                SettingDouble(state: state, key: "inference.llama_cpp.repeat_penalty", title: L("Repetition penalty (1 = off)"), range: 1...2, step: 0.05)
                SettingInt(state: state, key: "inference.llama_cpp.seed", title: L("Seed (-1 = random)"), range: -1...2_147_483_647)
            }
            Section(L("MLX engine (MLX models, applies on the next load)")) {
                SettingInt(state: state, key: "inference.mlx.cache_limit_mb", title: L("Buffer cache limit"), range: 0...8192, step: 64, unit: " MB")
                SettingDouble(state: state, key: "inference.mlx.min_p", title: L("Min-p (0 = off)"), range: 0...1, step: 0.01)
                SettingDouble(state: state, key: "inference.mlx.repetition_penalty", title: L("Repetition penalty (1 = off)"), range: 1...2, step: 0.05)
                SettingInt(state: state, key: "inference.mlx.seed", title: L("Seed (-1 = random)"), range: -1...2_147_483_647)
            }
            Section(L("Startup model")) {
                SettingToggle(state: state, key: "model.load_on_startup", title: L("Load a model when the core starts"))
                SettingChoice(state: state, key: "model.default_id", title: L("Model"),
                              options: [("", L("None"))] + state.models.filter(\.available).map { ($0.id, $0.displayName) })
            }
        }
        .formStyle(.grouped)
        .task { await state.refreshRouting() }
        .onChange(of: state.setting("routing.mode")) { Task { await state.refreshRouting() } }
    }

    private func rescan() async {
        _ = try? await state.connection.call(CoreRequests.ModelList.self, ModelListPayload(refresh: true))
        await state.refreshModels()
    }

    private func pickCustom() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = L("Choose a .gguf file or an MLX model folder (with config.json and .safetensors)")
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task { await state.registerCustomModel(path: url.path) }
    }
}

struct ModelRow: View {
    let state: AppState
    let model: ModelDescriptor
    let isLoaded: Bool
    let showEstimate: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            VStack(alignment: .leading, spacing: 2) {
                HStack {
                    Text(model.displayName).bold()
                    if isLoaded { Text(stateText(state.modelStatus?.state.rawValue ?? "")).font(.caption).foregroundStyle(.green) }
                }
                Text([
                    model.engine == .mlx ? "MLX" : "llama.cpp",
                    model.format.rawValue.uppercased(),
                    model.quantization,
                    model.available ? Bytes.format(model.sizeBytes) : L("not installed"),
                    model.architecture.map { L("context \($0.nativeContextLength)") },
                    stateText(model.source.rawValue),
                ].compactMap { $0 }.joined(separator: " · "))
                .font(.caption).foregroundStyle(.secondary)
                if let note = model.note { Text(coreText(note)).font(.caption2).foregroundStyle(.secondary) }
                if let path = model.path { Text(path).font(.caption2).foregroundStyle(.tertiary).lineLimit(1).truncationMode(.middle) }
            }
            Spacer()
            if model.available {
                Button(L("Estimate"), action: showEstimate)
                if isLoaded {
                    Button(L("Unload")) { Task { await state.unloadModel() } }
                } else {
                    Button(state.modelStatus?.model == nil ? L("Load") : L("Switch")) {
                        Task { await state.activate(modelID: model.id, params: state.inferenceParamsFromSettings()) }
                    }
                    .disabled(state.modelBusy)
                }
            }
            if model.source == .custom {
                Button(role: .destructive) { Task { await state.unregisterCustomModel(id: model.id) } } label: {
                    Image(systemName: "trash")
                }
                .help(L("Remove from the list (the file is not deleted)"))
                .disabled(isLoaded)
            }
        }
    }
}

struct ScreenPrivacyTab: View {
    @Bindable var state: AppState
    @State private var newApp = ""
    @State private var showText = false

    var body: some View {
        Form {
            Section {
                VStack(alignment: .leading, spacing: 2) {
                    Toggle(L("Allow screen capture"), isOn: Binding(
                        get: { state.setting("screen.capture_enabled")?.boolValue ?? false },
                        set: { value in Task { await state.setScreenCapture(enabled: value) } }
                    ))
                    Text(L("Off by default. While it is off, no screen helper runs and nothing is captured. Turning it off discards every kept capture."))
                        .font(.caption).foregroundStyle(.secondary)
                }
                SettingInt(state: state, key: "screen.capture_interval_seconds", title: L("Capture every"), range: 0...3600, step: 5, unit: L(" s"))
                SettingToggle(state: state, key: "screen.redact_secure_fields", title: L("Black out password fields"))
                SettingInt(state: state, key: "screen.retention_hours", title: L("Keep captures for"), range: 0...168, unit: L(" h"))
            } footer: {
                Text(L("Captured text goes into the assistant's prompt only as untrusted data, at most 5 % of the context. Images never leave the helper; text is kept in memory only, never on disk."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section(L("macOS permissions")) {
                ScreenStatusRows(state: state)
                PermissionRow(state: state, permission: .screenRecording, title: L("Screen Recording"),
                              detail: L("Needed to read the screen."))
                PermissionRow(state: state, permission: .accessibility, title: accessibilityName,
                              detail: L("Needed to find password fields and black them out."))
                Text(NativePermission.accessibilityMoved
                     ? L("Screen Recording: turn on LocalAIAssistant under System Settings → Privacy & Security, then quit and reopen it. System & App Protection Override: press Ask macOS here, then add the app there with + (Recently Requested), pick Choose Apps, and set only the apps you need to Always. Apps you did not choose are neither captured nor operated.")
                     : L("""
                macOS asks once. If you said no, or nothing appears, open System Settings → Privacy & Security, \
                turn on the app that runs the assistant (LocalAIAssistant, or Terminal when you started it from a terminal) \
                under Screen Recording and Accessibility, then quit and reopen it.
                """))
                .font(.caption).foregroundStyle(.secondary)
            }
            Section(L("Captures")) {
                HStack {
                    Button(L("Capture now")) { Task { await state.captureScreenNow() } }
                        .disabled(!(state.screen?.enabled ?? false))
                    Button(L("Delete kept captures"), role: .destructive) { Task { await state.clearScreenHistory() } }
                        .disabled((state.screen?.history ?? 0) == 0 && state.lastScreenCapture == nil)
                    Spacer()
                    if let counters = state.screen?.counters {
                        Text(L("\(counters.captured) read · \(counters.unchanged) unchanged · \(counters.excluded) excluded"))
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                if let last = state.lastScreenCapture {
                    LabeledContent(L("Last attempt"), value: Self.describe(last))
                    if let text = last.text, !text.isEmpty {
                        DisclosureGroup(L("What the assistant sees (\(text.count) characters)"), isExpanded: $showText) {
                            ScrollView { Text(text).font(.caption.monospaced()).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading) }
                                .frame(maxHeight: 140)
                        }
                    }
                }
            }
            Section(L("Never capture these apps (bundle identifiers)")) {
                let apps = excluded
                ForEach(apps, id: \.self) { app in
                    HStack {
                        Text(app)
                        Spacer()
                        Button(role: .destructive) { save(apps.filter { $0 != app }) } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.borderless)
                    }
                }
                HStack {
                    TextField("com.example.App", text: $newApp)
                    Button(L("Add")) {
                        let id = newApp.trimmingCharacters(in: .whitespaces)
                        guard !id.isEmpty, !apps.contains(id) else { return }
                        save(apps + [id])
                        newApp = ""
                    }
                }
                Text(L("Checked before anything is read: while one of these apps is in front, nothing is captured, and its windows are left out of every capture."))
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .task { await state.refreshScreen() }
    }

    static func describe(_ captured: ScreenCapturedPayload) -> String {
        let app = captured.capture?.appName ?? captured.frontmostApp ?? L("unknown app")
        switch captured.outcome {
        case .captured: return L("Read \(app)")
        case .unchanged: return L("\(app): nothing new on screen")
        case .excluded: return L("Skipped \(app) (excluded)")
        }
    }

    private var excluded: [String] {
        if case .array(let values)? = state.setting("screen.excluded_apps") { return values.compactMap(\.stringValue) }
        return []
    }

    private func save(_ apps: [String]) {
        Task { await state.updateSettings(["screen.excluded_apps": .array(apps.map { .string($0) })]) }
    }
}

struct ScreenStatusRows: View {
    let state: AppState

    var body: some View {
        if let screen = state.screen {
            if !screen.available {
                Label(L("Screen helper not found. Build it with `swift build` in apps/macos."), systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
            } else if screen.helperRunning, let pid = screen.helperPID {
                LabeledContent(L("Screen helper"), value: L("running (pid \(pid))"))
            } else {
                LabeledContent(L("Screen helper"), value: screen.enabled ? L("not started") : "off")
            }
            if let error = screen.lastError {
                Text(coreText(error)).font(.caption).foregroundStyle(.red)
            }
        }
    }
}

/// What System Settings calls the permission on this macOS.
@MainActor var accessibilityName: String {
    NativePermission.accessibilityMoved ? L("System & App Protection Override") : L("Accessibility")
}

struct PermissionRow: View {
    let state: AppState
    let permission: NativePermission
    let title: String
    let detail: String

    private var granted: Bool? {
        switch permission {
        case .screenRecording: state.screen?.permissions.screenRecording
        case .accessibility: state.screen?.permissions.accessibility
        }
    }

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(detail).font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            switch granted {
            case .some(true):
                Label(L("Granted"), systemImage: "checkmark.circle.fill").foregroundStyle(.green)
            case .some(false):
                Button(L("Ask macOS")) { Task { await state.requestScreenPermission(permission) } }
                Button(L("Open Settings")) { NSWorkspace.shared.open(permission.settingsURL) }
            case .none:
                Text(L("Turn on capture to check")).font(.caption).foregroundStyle(.secondary)
            }
        }
    }
}

struct AccountsTab: View {
    @Bindable var state: AppState

    private var readOnly: Bool { state.setting("accounts.read_only")?.boolValue ?? true }

    var body: some View {
        Form {
            Section {
                if let list = state.accounts, !list.accounts.isEmpty {
                    ForEach(list.accounts) { account in
                        AccountRow(state: state, account: account, readOnly: readOnly)
                    }
                } else {
                    Text(L("No account linked.")).foregroundStyle(.secondary)
                }
                HStack {
                    if let pending = state.pendingLink {
                        ProgressView().controlSize(.small)
                        Text(L("Waiting for Google in your browser (until \(pending.expiresAt.shown(date: .omitted, time: .shortened)))"))
                            .font(.caption)
                        Spacer()
                        Button(L("Cancel")) { state.cancelLink() }
                    } else {
                        Button(L("Link Google account")) { state.linkGoogleAccount() }
                            .disabled(state.accounts?.configured != true || state.linking)
                        Spacer()
                        Button(L("Refresh list")) { Task { await state.refreshAccounts() } }
                    }
                }
            } header: { Text(L("Linked accounts")) } footer: {
                if state.accounts?.configured == false {
                    Text(L("Linking needs a Google OAuth client (desktop app type). Put its id in the core's config.toml under [accounts] google_client_id, then restart the core."))
                        .font(.caption).foregroundStyle(.secondary)
                } else {
                    Text(L("Sign-in happens in your browser (Google's page, PKCE). The refresh token is stored only in the macOS Keychain; the access token only in the core's memory. Neither is written to the database, logs or messages."))
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            Section {
                Toggle(L("Read-only access to linked accounts"), isOn: Binding(
                    get: { readOnly },
                    set: { value in Task { await state.setAccountsReadOnly(value) } }
                ))
                Text(readOnly
                     ? L("Agent tasks may search and read mail and list events (after you allow it for that account). Sending and adding events is refused. New links ask Google for read scopes only.")
                     : L("Agent tasks may also send mail and add events, each one only after you confirm that exact mail or event. Accounts linked while read-only must be linked again to get the send scopes."))
                    .font(.caption).foregroundStyle(.secondary)
                Toggle(L("Ask before sending mail or changing calendars"), isOn: .constant(true))
                    .disabled(true)
                Text(L("Always on: every send or new event needs your confirmation for that one action. An earlier approval never covers the next one."))
                    .font(.caption).foregroundStyle(.secondary)
            } header: { Text(L("What agent tasks may do")) }
            WebsiteLoginsSection(state: state)
        }
        .formStyle(.grouped)
        .task { await state.refreshAccounts() }
    }
}

struct AccountRow: View {
    let state: AppState
    let account: AccountInfo
    let readOnly: Bool
    @State private var confirmUnlink = false

    var body: some View {
        HStack(alignment: .top) {
            VStack(alignment: .leading, spacing: 2) {
                Text(account.email)
                if let name = account.displayName { Text(name).font(.caption).foregroundStyle(.secondary) }
                Text(access).font(.caption).foregroundStyle(.secondary)
                if account.status == .needsRelink {
                    Label(L("Google no longer accepts this link. Link it again."), systemImage: "exclamationmark.triangle.fill")
                        .font(.caption).foregroundStyle(.orange)
                } else if let error = account.lastError {
                    Text(coreText(error)).font(.caption).foregroundStyle(.red)
                }
            }
            Spacer()
            Button(L("Refresh")) { Task { await state.refreshAccountToken(account.id) } }
                .disabled(account.status == .needsRelink)
            Button(L("Unlink"), role: .destructive) { confirmUnlink = true }
        }
        .confirmationDialog(L("Unlink \(account.email)?"), isPresented: $confirmUnlink) {
            Button(L("Unlink"), role: .destructive) { Task { await state.unlinkAccount(account.id) } }
        } message: {
            Text(L("The token is revoked at Google, removed from the Keychain, and every permission you gave for this account is removed."))
        }
    }

    private var access: String {
        if !account.canWrite { return L("Read access (mail, calendar)") }
        return readOnly ? L("Send access granted, but read-only is on") : L("Read and send access")
    }
}

struct PermissionsTab: View {
    @Bindable var state: AppState

    var body: some View {
        Form {
            Section {
                SettingInt(state: state, key: "permissions.approval_timeout_seconds", title: L("Deny unanswered requests after"), range: 10...3600, step: 10, unit: L(" s"))
                SettingInt(state: state, key: "ui.approval_disconnect_grace_seconds", title: L("Deny at once when the app is closed, after"), range: 0...600, step: 5, unit: L(" s"))
            } header: { Text(L("Approvals")) } footer: {
                Text(L("Approvals are shown in this app. While it is not running, agent tasks cannot be approved: their requests are denied."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                SettingToggle(state: state, key: "browser.enabled", title: L("Let agent tasks use the browser"))
                SettingInt(state: state, key: "browser.max_sessions", title: L("Open sessions at most"), range: 1...8, unit: "")
                SettingInt(state: state, key: "browser.memory_limit_mb", title: L("Browser memory limit"), range: 256...8192, step: 256, unit: " MB")
                SettingInt(state: state, key: "browser.idle_close_seconds", title: L("Close idle sessions after"), range: 60...86_400, step: 60, unit: L(" s"))
                SettingInt(state: state, key: "browser.navigation_retries", title: L("Retry a page that failed to open"), range: 0...5, unit: L(" times"))
                SettingToggle(state: state, key: "browser.downloads_enabled", title: L("Allow downloads into the downloads folder"))
                SettingInt(state: state, key: "browser.download_max_mb", title: L("Largest download"), range: 1...4096, step: 10, unit: " MB")
                SettingInt(state: state, key: "browser.download_timeout_seconds", title: L("Cancel a download after"), range: 10...3600, step: 10, unit: L(" s"))
            } header: { Text(L("Browser")) } footer: {
                Text(L("Agent tasks open sites only after you approve each new site. Submitting forms, signing in and uploading files always need your confirmation, every time. Only plain page opens that failed with a network error or a timeout are retried, never form submits or clicks. Downloads go only to the assistant's downloads folder and are never opened or run. Browser memory is separate from the model budget."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section(L("Sites agents may open without asking")) {
                StringListSetting(state: state, key: "browser.allowed_origins", placeholder: "example.com, *.example.com or https://example.com")
            }
            Section(L("Sites agents may never open")) {
                StringListSetting(state: state, key: "browser.blocked_origins", placeholder: "ads.example.com")
            }
            Section(L("Granted permissions")) {
                if state.grants.isEmpty { Text(L("None")).foregroundStyle(.secondary) }
                ForEach(state.grants) { grant in
                    HStack {
                        VStack(alignment: .leading) {
                            Text(coreText(grant.capability)).bold()
                            Text("\(stateText(grant.scope.rawValue)) · \(grant.requester)\(grant.resource.map { " · \($0)" } ?? "")")
                                .font(.caption).foregroundStyle(.secondary).lineLimit(2)
                        }
                        Spacer()
                        Button(L("Revoke"), role: .destructive) { Task { await state.revoke(grant) } }
                    }
                }
            }
        }
        .formStyle(.grouped)
        .task { await state.refreshGrants() }
    }
}

struct ResourcesTab: View {
    @Bindable var state: AppState
    private let gb = 1_000_000_000

    var body: some View {
        Form {
            Section {
                let budget = state.setting("resources.model_memory_budget_bytes")?.intValue ?? 15 * gb
                Stepper(value: Binding(
                    get: { budget / gb },
                    set: { value in Task { await state.updateSettings(["resources.model_memory_budget_bytes": .number(Double(value * gb))]) } }
                ), in: 1...15) {
                    LabeledContent(L("Model memory budget"), value: Bytes.format(budget))
                }
                Text(L("Covers weights, KV cache, engine overhead and running generations together. It can be lowered but never raised above the 15 GB hard cap; a model that would not fit is refused before it loads, and an engine that grows past it is stopped."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section(L("Adaptive throttling")) {
                SettingToggle(state: state, key: "resources.adaptive_throttling",
                              title: L("Slow down background work when the Mac is under pressure"))
                Text(L("Watches memory pressure, CPU load, temperature and battery. Under pressure the assistant paces replies, uses a smaller context, defers memory consolidation, runs fewer scheduled tasks and browser sessions, and captures the screen less often. It never raises a limit you set, and the model memory budget is never changed."))
                    .font(.caption).foregroundStyle(.secondary)
                if let governor = state.dashboard?.resources.governor {
                    GovernorStatusRow(governor: governor)
                }
            }
            if let dashboard = state.dashboard {
                Section(L("Now")) {
                    MemoryCard(resources: dashboard.resources, model: dashboard.model)
                }
            }
        }
        .formStyle(.grouped)
    }
}

/// The governor's level and why, as `resources.snapshot` reports it.
struct GovernorStatusRow: View {
    let governor: GovernorState

    var body: some View {
        LabeledContent(L("Pressure level")) {
            Text(governor.enabled ? stateText(governor.level.rawValue).capitalized : L("Off"))
                .foregroundStyle(color)
        }
        if governor.enabled, !governor.reasons.isEmpty {
            Text(governor.reasons.map(coreText).joined(separator: ", "))
                .font(.caption).foregroundStyle(.secondary)
        }
        if let error = governor.lastError {
            Text(L("Last reading failed: \(coreText(error))")).font(.caption).foregroundStyle(.orange)
        }
    }

    private var color: Color {
        guard governor.enabled else { return .secondary }
        switch governor.level {
        case .nominal: return .green
        case .reduced: return .caution
        case .constrained: return .orange
        case .critical: return .red
        }
    }
}

struct MemoryTab: View {
    @Bindable var state: AppState
    @State private var confirmClear = false

    var body: some View {
        Form {
            Section(L("Chat history")) {
                SettingToggle(state: state, key: "memory.persist_chat", title: L("Save chat history on this Mac"))
                SettingInt(state: state, key: "memory.retention_days", title: L("Delete messages older than"), range: 0...3650, unit: L(" days (0 = keep)"))
            }
            Section(L("Context and long-term memory")) {
                SettingInt(state: state, key: "memory.context_token_budget", title: L("Active context limit"), range: 4_000...100_000, step: 1_000, unit: L(" tokens"))
                SettingToggle(state: state, key: "memory.auto_consolidate", title: L("Consolidate into long-term memory automatically"))
                SettingInt(state: state, key: "memory.retrieval_max_items", title: L("Memories recalled per message"), range: 0...50, unit: "")
                SettingToggle(state: state, key: "memory.agent_can_read_sensitive", title: L("Let agent tasks read sensitive memories"))
            }
            EmbeddingsSection(state: state)
            Section(L("Agent tasks")) {
                SettingInt(state: state, key: "agent.max_steps", title: L("Steps per task"), range: 1...100, unit: "")
                SettingInt(state: state, key: "agent.max_tool_calls", title: L("Tool calls per task"), range: 1...200, unit: "")
                SettingInt(state: state, key: "agent.tool_timeout_seconds", title: L("Tool timeout"), range: 1...120, unit: L(" s"))
            }
            Section(L("Stored")) {
                if let stats = state.memoryStats {
                    LabeledContent(L("Sessions"), value: "\(stats.sessions)")
                    LabeledContent(L("Messages"), value: "\(stats.messages)")
                    LabeledContent(L("Database size"), value: Bytes.format(stats.databaseBytes))
                    if let oldest = stats.oldestMessageAt { LabeledContent(L("Oldest message"), value: oldest.shown()) }
                }
                Button(L("Delete all chat history and memories…"), role: .destructive) { confirmClear = true }
            }
        }
        .formStyle(.grouped)
        .task { await state.refreshMemoryStats() }
        .confirmationDialog(L("Delete all chat history and memories?"), isPresented: $confirmClear) {
            Button(L("Delete"), role: .destructive) { Task { await state.clearMemory() } }
        } message: {
            Text(L("This removes every chat session and message, every long-term memory, summary and agent task from this Mac. It cannot be undone."))
        }
    }
}

/// Semantic (hybrid) recall: the local embedding model, its worker and the batch reindex.
struct EmbeddingsSection: View {
    @Bindable var state: AppState

    var body: some View {
        Section(L("Semantic recall (embeddings)")) {
            SettingToggle(state: state, key: "memory.embeddings_enabled", title: L("Find memories by meaning (Korean and English)"))
            modelPicker
            if let status = state.embeddingsStatus {
                LabeledContent(L("Worker"), value: workerText(status.worker))
                if let error = status.worker.lastError {
                    Text(coreText(error)).font(.caption).foregroundStyle(.orange)
                }
                LabeledContent(L("Indexed"), value: L("\(status.indexed) of \(status.eligible) memories"))
                if status.eligible > 0 {
                    ProgressView(value: Double(status.indexed), total: Double(max(status.eligible, 1)))
                }
                if let job = status.job { jobRow(job) }
                HStack {
                    if status.reindexing {
                        Button(L("Cancel reindex")) { Task { await state.cancelReindex() } }
                    } else {
                        Button(L("Embed missing")) { Task { await state.startReindex() } }
                            .disabled(!status.enabled || status.model == nil || status.stale == 0)
                        Button(L("Re-embed all")) { Task { await state.startReindex(force: true) } }
                            .disabled(!status.enabled || status.model == nil || status.eligible == 0)
                    }
                }
                Text(L("The embedding model shares the 15 GB model budget and always gives way to the chat model."))
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .task {
            // Poll while the tab is open: worker state and reindex progress change on their own.
            while !Task.isCancelled {
                await state.refreshEmbeddings()
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }

    @ViewBuilder private var modelPicker: some View {
        let current = state.setting("memory.embedding_model_id")?.stringValue ?? ""
        let models = state.embeddingsStatus?.availableModels ?? []
        VStack(alignment: .leading, spacing: 2) {
            Picker(L("Model"), selection: Binding(
                get: { state.embeddingsStatus?.model?.id ?? current },
                set: { value in Task { await state.updateSettings(["memory.embedding_model_id": .string(value)]) } }
            )) {
                if !models.contains(where: { $0.id == (state.embeddingsStatus?.model?.id ?? current) }) {
                    Text(L("\(current) (not found)")).tag(current)
                }
                ForEach(models) { model in
                    Text("\(model.id) · \(model.dimensions)d · \(Bytes.format(model.sizeBytes))").tag(model.id)
                }
            }
            if models.isEmpty {
                Text(L("Put a GGUF embedding model (e.g. Qwen3-Embedding-0.6B) in models/embeddings/."))
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    private func workerText(_ worker: EmbeddingWorkerStatus) -> String {
        var text: String
        switch worker.state {
        case .disabled: text = L("Off")
        case .unavailable: text = L("No model")
        case .idle: text = L("Idle (starts when needed)")
        case .loading: text = L("Loading")
        case .ready: text = L("Running")
        case .evicted: text = L("Paused for the chat model")
        case .failed: text = L("Failed")
        }
        if let resident = worker.residentBytes { text += " · " + Bytes.format(resident) }
        if worker.evictions > 0 { text += " · " + L("yielded \(worker.evictions)×") }
        return text
    }

    @ViewBuilder private func jobRow(_ job: EmbeddingReindexJob) -> some View {
        let label: String = switch job.status {
        case .running: L("Reindexing")
        case .paused: L("Reindex waiting")
        case .completed: L("Last reindex done")
        case .cancelled: L("Last reindex cancelled")
        case .failed: L("Last reindex failed")
        }
        LabeledContent(label, value: "\(job.done)/\(job.total)" + (job.failed > 0 ? " · " + L("\(job.failed) failed") : ""))
        if let reason = job.pauseReason, job.status == .paused {
            Text(coreText(reason)).font(.caption).foregroundStyle(.secondary)
        }
        if let error = job.error, job.status == .failed {
            Text(coreText(error)).font(.caption).foregroundStyle(.orange)
        }
    }
}

struct StartupTab: View {
    @Bindable var state: AppState
    @State private var loginStatus = LoginItem.status
    @State private var loginError: String?

    var body: some View {
        Form {
            Section(L("App")) {
                Toggle(L("Open at login"), isOn: Binding(
                    get: { LoginItem.isEnabled },
                    set: { enabled in
                        do {
                            try LoginItem.set(enabled: enabled)
                            loginError = nil
                        } catch {
                            loginError = String(describing: error)
                        }
                        loginStatus = LoginItem.status
                        Task { await state.updateSettings(["ui.launch_at_login": .bool(enabled)]) }
                    }
                ))
                .disabled(!LoginItem.isBundled)
                Text(loginStatus).font(.caption).foregroundStyle(.secondary)
                if let loginError { Text(loginError).font(.caption).foregroundStyle(.red) }
                SettingToggle(state: state, key: "ui.start_core_with_app", title: L("Start the Agent Core with the app"))
                SettingToggle(state: state, key: "ui.show_notifications", title: L("Show notifications"))
            }
            Section(L("Shortcuts")) {
                SettingChoice(state: state, key: "ui.chat_hotkey", title: L("Open chat"),
                              options: [("control+option+space", "⌃⌥Space"), ("option+space", "⌥Space"), ("command+shift+space", "⇧⌘Space"), ("off", L("Off"))])
                SettingChoice(state: state, key: "ui.dashboard_hotkey", title: L("Open dashboard"),
                              options: [("control+option+d", "⌃⌥D"), ("command+shift+d", "⇧⌘D"), ("off", L("Off"))])
            }
        }
        .formStyle(.grouped)
    }
}

/// Edits a setting that is a list of strings (validated by the core, which rejects bad entries).
struct StringListSetting: View {
    @Bindable var state: AppState
    let key: String
    let placeholder: String
    @State private var draft = ""

    private var values: [String] {
        if case .array(let items)? = state.setting(key) { return items.compactMap(\.stringValue) }
        return []
    }

    var body: some View {
        if values.isEmpty { Text(L("None")).foregroundStyle(.secondary) }
        ForEach(values, id: \.self) { value in
            HStack {
                Text(value).font(.callout.monospaced()).textSelection(.enabled)
                Spacer()
                Button(role: .destructive) { save(values.filter { $0 != value }) } label: { Image(systemName: "minus.circle") }
                    .buttonStyle(.borderless)
            }
        }
        HStack {
            TextField(placeholder, text: $draft)
            Button(L("Add")) {
                let entry = draft.trimmingCharacters(in: .whitespaces)
                guard !entry.isEmpty, !values.contains(entry) else { return }
                save(values + [entry])
                draft = ""
            }
        }
    }

    private func save(_ list: [String]) {
        Task { await state.updateSettings([key: .array(list.map { .string($0) })]) }
    }
}
