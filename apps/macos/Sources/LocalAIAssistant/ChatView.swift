import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Compact chat: used in the menu bar popover and in the floating panel (global hotkey).
struct ChatView: View {
    @Bindable var state: AppState
    var openDashboard: () -> Void
    var openSettings: () -> Void
    var openAgents: () -> Void = {}
    var openMemory: () -> Void = {}
    @State private var draft = ""
    @FocusState private var inputFocused: Bool

    var body: some View {
        VStack(spacing: 0) {
            ChatHeader(state: state, openDashboard: openDashboard, openSettings: openSettings,
                       openAgents: openAgents, openMemory: openMemory)
            if state.phase.isConnected, state.engineEnabled { RouteBar(state: state) }
            ContextGauge(state: state)
            Divider()
            if state.phase.isConnected, !state.engineEnabled {
                EngineOffBanner(state: state)
                Divider()
            }
            transcript
            if let error = state.lastError {
                ErrorBanner(message: error) { state.clearError() }
            }
            Divider()
            input
        }
        .frame(minWidth: 360, idealWidth: 400, minHeight: 420, idealHeight: 520)
        .onAppear { inputFocused = true }
    }

    private var transcript: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    if state.transcript.isEmpty {
                        EmptyChatHint(state: state)
                    }
                    ForEach(state.transcript) { line in
                        VStack(alignment: .leading, spacing: 6) {
                            if line.role == .assistant, line.toolTaskID != nil {
                                ToolActivityView(state: state, line: line)
                            }
                            ChatBubble(line: line, wait: state.replyWait) { Task { await state.newSession() } }
                        }
                        .id(line.id)
                    }
                }
                .padding(12)
                // Outside the lazy stack: scrolled out of sight it must keep what was typed.
                if let request = state.accountRequest {
                    ConnectAccountView(state: state, request: request)
                        .id(request.id)
                        .padding([.horizontal, .bottom], 12)
                    Color.clear.frame(height: 1).id(Self.signInEnd)
                }
            }
            .onChange(of: state.accountRequest?.id) { showSignIn(proxy) }
            .onChange(of: state.logins?.window?.step) { showSignIn(proxy) }
            .onChange(of: state.boxSignIn) { showSignIn(proxy) }
            .onChange(of: state.transcript.last?.text) {
                if state.accountRequest != nil { return showSignIn(proxy) }
                if let last = state.transcript.last { proxy.scrollTo(last.id, anchor: .bottom) }
            }
            .onChange(of: state.transcript.last.map { state.toolSteps(for: $0).count }) {
                if let last = state.transcript.last { proxy.scrollTo(last.id, anchor: .bottom) }
            }
        }
    }

    private static let signInEnd = "signInEnd"

    private func showSignIn(_ proxy: ScrollViewProxy) {
        guard state.accountRequest != nil else { return }
        Task { @MainActor in // after the box has its new height
            try? await Task.sleep(for: .milliseconds(80))
            withAnimation { proxy.scrollTo(Self.signInEnd, anchor: .bottom) }
        }
    }

    private var canSend: Bool { state.canAnswer }

    private var input: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField(placeholder, text: $draft, axis: .vertical)
                .textFieldStyle(.plain)
                .lineLimit(1...6)
                .focused($inputFocused)
                .onChange(of: state.focusInputRequests) { inputFocused = true }
                .onSubmit(send)
                .disabled(!state.phase.isConnected)
                .accessibilityIdentifier("chat.input")
            if state.isGenerating {
                Button {
                    state.cancelGeneration()
                } label: {
                    Image(systemName: "stop.circle.fill").font(.title2)
                }
                .buttonStyle(.plain)
                .help(L("Stop (also stops any tools the reply is using)"))
                .accessibilityLabel(L("Stop"))
                .keyboardShortcut(".", modifiers: .command)
            } else {
                Button(action: send) {
                    Image(systemName: "arrow.up.circle.fill").font(.title2)
                }
                .buttonStyle(.plain)
                .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !canSend)
                .help(L("Send (Return)"))
                .accessibilityLabel(L("Send"))
            }
        }
        .padding(10)
    }

    private var placeholder: String {
        if !state.phase.isConnected { return L("Waiting for the core…") }
        if !state.engineEnabled { return L("The AI engine is off") }
        if !state.canAnswer { return L("Set up a cloud or local model in Settings to start chatting") }
        return L("Message the assistant")
    }

    private func send() {
        let text = draft
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, canSend, !state.isGenerating else { return }
        draft = ""
        state.submit(text)
    }
}

struct ChatHeader: View {
    @Bindable var state: AppState
    var openDashboard: () -> Void
    var openSettings: () -> Void
    var openAgents: () -> Void = {}
    var openMemory: () -> Void = {}
    /// Tests: a model name to lay out instead of the loaded model's.
    var titleOverride: String? = nil

    var body: some View {
        // One line at every width: the model name gives way first (it truncates), then the
        // memory figure shortens and finally becomes an icon; the buttons keep their size.
        HStack(spacing: 6) {
            StatusDot(state: state)
            ModelMenu(state: state, titleOverride: titleOverride)
                .frame(minWidth: 110, alignment: .leading)
                .layoutPriority(0)
            Spacer(minLength: 2)
            MemoryFigure(state: state).layoutPriority(1)
            HStack(spacing: 2) {
                EnginePowerButton(state: state)
                EffortMenu(state: state)
                SessionMenu(state: state)
                headerButton("square.and.pencil", L("New chat")) { Task { await state.newSession() } }
                    .disabled(state.isStartingNewChat)
                headerButton("list.bullet.rectangle.portrait", L("Agent tasks"), action: openAgents)
                headerButton("brain", L("Long-term memory"), action: openMemory)
                headerButton("gauge.with.dots.needle.33percent", L("Task dashboard"), action: openDashboard)
                headerButton("gearshape", L("Settings"), action: openSettings)
            }
            .fixedSize()
            .layoutPriority(2)
        }
        .lineLimit(1)
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
    }

    private func headerButton(_ symbol: String, _ label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol).frame(width: 20, height: 20).contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(label)
        .accessibilityLabel(label)
    }
}

/// Model memory in use / budget, shortened to fit (full → short → icon, the figure in its tooltip).
struct MemoryFigure: View {
    let state: AppState

    var body: some View {
        if let used = state.dashboard?.resources {
            let bytes = used.measuredModelBytes ?? used.reservedBytes
            let help = L("Model memory: \(Bytes.format(bytes)) in use of a \(Bytes.format(used.budgetBytes)) budget (hard cap 15 GB)")
            ViewThatFits(in: .horizontal) {
                Text("\(Bytes.format(bytes)) / \(Bytes.format(used.budgetBytes))")
                Text(L("\(Self.short(bytes))/\(Self.short(used.budgetBytes)) GB"))
                Image(systemName: "memorychip")
            }
            .font(.caption.monospacedDigit())
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .help(help)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(help)
        }
    }

    static func short(_ bytes: Int) -> String {
        let gb = Double(bytes) / 1_000_000_000
        return gb >= 10 ? String(format: "%.0f", gb) : String(format: "%.1f", gb)
    }
}

/// Turns the AI engine on or off. Off unloads the model, stops the embedding worker and cancels
/// agent tasks; nothing loads a model again until it is turned back on.
struct EnginePowerButton: View {
    let state: AppState

    var body: some View {
        let on = state.engineEnabled
        let label = on ? L("AI engine on — turn off (unloads the model and stops all AI work)") : L("AI engine off — turn on")
        Button {
            Task { await state.setEngineEnabled(!on) }
        } label: {
            Image(systemName: "power")
                .foregroundStyle(on ? Color.green : Color.secondary)
                .frame(width: 20, height: 20).contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .disabled(!state.phase.isConnected)
        .help(label)
        .accessibilityLabel(label)
        .accessibilityIdentifier("engine.power")
    }
}

/// Shown while the AI engine is off.
struct EngineOffBanner: View {
    let state: AppState

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "power.circle").foregroundStyle(.secondary).font(.title3)
            VStack(alignment: .leading, spacing: 2) {
                Text(L("AI engine is off")).font(.callout.weight(.semibold))
                Text(L("No model is loaded and no AI work runs, scheduled tasks wait."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            Button(L("Turn on")) { Task { await state.setEngineEnabled(true) } }
                .controlSize(.small)
                .accessibilityIdentifier("engine.turnOn")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Color.secondary.opacity(0.08))
    }
}

struct StatusDot: View {
    let state: AppState

    var color: Color {
        guard state.phase.isConnected else { return .red }
        if !state.engineEnabled || state.dashboard?.suspended == true { return .gray }
        switch state.modelStatus?.state {
        case .ready: return .green
        case .generating, .loading, .unloading: return .blue
        case .crashed, .failed: return .orange
        default: return state.canAnswer ? .green : .caution
        }
    }

    var body: some View {
        Circle().fill(color).frame(width: 8, height: 8)
            .help(state.phase.isConnected ? (stateText(state.modelStatus?.state.rawValue ?? "")) : state.phase.label)
    }
}

struct ModelMenu: View {
    @Bindable var state: AppState
    var titleOverride: String? = nil

    var body: some View {
        Menu {
            let available = state.models.filter(\.available)
            if available.isEmpty {
                Text(L("No local models found"))
            }
            ForEach(available) { model in
                Button {
                    Task { await state.activate(modelID: model.id, params: state.inferenceParamsFromSettings()) }
                } label: {
                    if model.id == state.modelStatus?.model?.id {
                        Label(model.displayName, systemImage: "checkmark")
                    } else {
                        Text("\(model.displayName) · \(model.engine == .mlx ? "MLX" : "llama.cpp") · \(Bytes.format(model.sizeBytes))")
                    }
                }
            }
            if !state.engineEnabled {
                Divider()
                Text(L("The AI engine is off"))
            }
            if state.modelStatus?.model != nil {
                Divider()
                Button(L("Unload model")) { Task { await state.unloadModel() } }
            }
        } label: {
            HStack(spacing: 4) {
                if state.modelBusy { ProgressView().controlSize(.small) }
                Text(titleOverride ?? title).lineLimit(1).truncationMode(.middle)
            }
        }
        .menuStyle(.borderlessButton)
        .help(titleOverride ?? title)
        .accessibilityLabel(L("Model: \(titleOverride ?? title)"))
        .disabled(!state.phase.isConnected || state.modelBusy)
    }

    private var title: String {
        guard state.phase.isConnected else { return state.phase.label }
        if !state.engineEnabled { return L("AI engine off") }
        guard let status = state.modelStatus else { return "…" }
        if let model = status.model {
            switch status.state {
            case .loading: return L("Loading \(model.displayName)…")
            case .crashed: return L("\(model.displayName) (restarting)")
            case .failed: return L("\(model.displayName) (stopped)")
            default: return model.displayName
            }
        }
        if state.routing?.cloud.state == .ready, let cloud = state.routing?.cloud.modelID { return L("Cloud: \(cloud)") }
        return state.canAnswer ? L("Loads when needed") : L("No model loaded")
    }
}

struct ChatBubble: View {
    let line: ChatLine
    var wait: ReplyWait = .looking
    var newChat: (() -> Void)?

    var body: some View {
        switch line.role {
        case .notice:
            Label(line.text, systemImage: "exclamationmark.triangle")
                .font(.caption)
                .foregroundStyle(.orange)
        case .user, .assistant:
            let isUser = line.role == .user
            HStack {
                if isUser { Spacer(minLength: 40) }
                VStack(alignment: .leading, spacing: 4) {
                    if line.text.isEmpty && line.streaming {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.mini)
                            Text(wait.label).font(.callout).foregroundStyle(.secondary)
                        }
                        .accessibilityElement(children: .combine)
                        .accessibilityIdentifier("chat.wait")
                    } else {
                        Text(line.text)
                            .lineSpacing(2)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if line.role == .assistant, !line.streaming, let footer {
                        Text(footer).font(.caption).foregroundStyle(.secondary)
                            .help(line.route.map { RouteLabel.detail($0) } ?? "")
                    }
                    if line.keptLocal, !line.streaming {
                        Label(L("This is personal, so this chat now stays on this Mac. For other topics a new chat is faster."),
                              systemImage: "lock.fill")
                            .font(.caption).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        if let newChat {
                            Button(L("New chat"), action: newChat).controlSize(.small)
                        }
                    }
                }
                .padding(.horizontal, 11)
                .padding(.vertical, 8)
                .background(
                    RoundedRectangle(cornerRadius: 12)
                        .fill(isUser ? Color.accentColor.opacity(0.18) : Color.secondary.opacity(0.12))
                )
                if !isUser { Spacer(minLength: 40) }
            }
        }
    }

    private var footer: String? {
        var parts: [String] = []
        if let route = line.route { parts.append(RouteLabel.text(route)) }
        if line.finishReason == .cancelled { parts.append(L("stopped")) }
        if line.finishReason == .length { parts.append(L("length limit")) }
        if let tokens = line.completionTokens, let ms = line.durationMs, ms > 0 {
            parts.append(L("\(tokens) tokens · \(String(format: "%.1f", Double(tokens) / (ms / 1000))) tok/s"))
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

struct EmptyChatHint: View {
    let state: AppState

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Local AI Assistant").font(.headline)
            Text(state.routingMode == .localOnly || !state.cloudUsable
                 ? L("Everything runs on this Mac. Models are loaded when they are needed and leave the memory afterwards.")
                 : L("A cloud model answers, so nothing large is loaded here. Anything about your screen, accounts or passwords stays on this Mac."))
                .font(.callout).foregroundStyle(.secondary)
            if state.phase.isConnected, !state.canAnswer {
                Text(state.models.contains(where: \.available)
                     ? L("Pick a model from the menu above, or set up a cloud model in Settings › Model.")
                     : L("No model found. Put a GGUF file or MLX model folder in \(state.modelsDir ?? L("the models folder")), or add one in Settings › Model."))
                    .font(.callout)
            }
        }
        .padding(.vertical, 8)
    }
}

struct ErrorBanner: View {
    let message: String
    let dismiss: () -> Void

    var body: some View {
        HStack(alignment: .top) {
            Image(systemName: "exclamationmark.octagon.fill").foregroundStyle(.red)
            Text(message).font(.caption).lineLimit(4).textSelection(.enabled)
            Spacer()
            Button(action: dismiss) { Image(systemName: "xmark") }.buttonStyle(.borderless)
        }
        .padding(8)
        .background(Color.red.opacity(0.08))
    }
}
