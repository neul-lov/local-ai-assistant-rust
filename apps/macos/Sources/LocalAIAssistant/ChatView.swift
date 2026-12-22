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
            ContextGauge(state: state)
            Divider()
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
                        ChatBubble(line: line).id(line.id)
                    }
                }
                .padding(12)
            }
            .onChange(of: state.transcript.last?.text) {
                if let last = state.transcript.last { proxy.scrollTo(last.id, anchor: .bottom) }
            }
        }
    }

    private var canSend: Bool {
        state.phase.isConnected && (state.modelStatus?.state == .ready || state.modelStatus?.state == .generating)
    }

    private var input: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField(placeholder, text: $draft, axis: .vertical)
                .textFieldStyle(.plain)
                .lineLimit(1...6)
                .focused($inputFocused)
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
                .help("Stop generating")
                .keyboardShortcut(".", modifiers: .command)
            } else {
                Button(action: send) {
                    Image(systemName: "arrow.up.circle.fill").font(.title2)
                }
                .buttonStyle(.plain)
                .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !canSend)
                .help("Send (Return)")
            }
        }
        .padding(10)
    }

    private var placeholder: String {
        if !state.phase.isConnected { return "Waiting for the core…" }
        if state.modelStatus?.model == nil { return "Load a model to start chatting" }
        return "Message the assistant"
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

    var body: some View {
        HStack(spacing: 8) {
            StatusDot(state: state)
            ModelMenu(state: state)
            Spacer()
            if let used = state.dashboard?.resources {
                Text("\(Bytes.format(used.measuredModelBytes ?? used.reservedBytes)) / \(Bytes.format(used.budgetBytes))")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .help("Model memory: measured (or reserved) / budget (hard cap 15 GB)")
            }
            SessionMenu(state: state)
            Button { Task { await state.newSession() } } label: { Image(systemName: "square.and.pencil") }
                .buttonStyle(.borderless).help("New chat")
            Button(action: openAgents) { Image(systemName: "list.bullet.rectangle.portrait") }
                .buttonStyle(.borderless).help("Agent tasks")
            Button(action: openMemory) { Image(systemName: "brain") }
                .buttonStyle(.borderless).help("Long-term memory")
            Button(action: openDashboard) { Image(systemName: "gauge.with.dots.needle.33percent") }
                .buttonStyle(.borderless).help("Task dashboard")
            Button(action: openSettings) { Image(systemName: "gearshape") }
                .buttonStyle(.borderless).help("Settings")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }
}

struct StatusDot: View {
    let state: AppState

    var color: Color {
        guard state.phase.isConnected else { return .red }
        if state.dashboard?.suspended == true { return .gray }
        switch state.modelStatus?.state {
        case .ready: return .green
        case .generating, .loading, .unloading: return .blue
        case .crashed, .failed: return .orange
        default: return .caution
        }
    }

    var body: some View {
        Circle().fill(color).frame(width: 8, height: 8)
            .help(state.phase.isConnected ? (state.modelStatus?.state.rawValue ?? "") : state.phase.label)
    }
}

struct ModelMenu: View {
    @Bindable var state: AppState

    var body: some View {
        Menu {
            let available = state.models.filter(\.available)
            if available.isEmpty {
                Text("No local models found")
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
            if state.modelStatus?.model != nil {
                Divider()
                Button("Unload model") { Task { await state.unloadModel() } }
            }
        } label: {
            HStack(spacing: 4) {
                if state.modelBusy { ProgressView().controlSize(.small) }
                Text(title).lineLimit(1)
            }
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
        .disabled(!state.phase.isConnected || state.modelBusy)
    }

    private var title: String {
        guard state.phase.isConnected else { return state.phase.label }
        guard let status = state.modelStatus else { return "…" }
        if let model = status.model {
            switch status.state {
            case .loading: return "Loading \(model.displayName)…"
            case .crashed: return "\(model.displayName) (restarting)"
            case .failed: return "\(model.displayName) (stopped)"
            default: return model.displayName
            }
        }
        return "No model loaded"
    }
}

struct ChatBubble: View {
    let line: ChatLine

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
                    Text(line.text.isEmpty && line.streaming ? "…" : line.text)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if line.role == .assistant, !line.streaming, let footer {
                        Text(footer).font(.caption2).foregroundStyle(.secondary)
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 7)
                .background(
                    RoundedRectangle(cornerRadius: 10)
                        .fill(isUser ? Color.accentColor.opacity(0.18) : Color.secondary.opacity(0.12))
                )
                if !isUser { Spacer(minLength: 40) }
            }
        }
    }

    private var footer: String? {
        var parts: [String] = []
        if line.finishReason == .cancelled { parts.append("stopped") }
        if line.finishReason == .length { parts.append("length limit") }
        if let tokens = line.completionTokens, let ms = line.durationMs, ms > 0 {
            parts.append(String(format: "%d tokens · %.1f tok/s", tokens, Double(tokens) / (ms / 1000)))
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

struct EmptyChatHint: View {
    let state: AppState

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Local AI Assistant").font(.headline)
            Text("Everything runs on this Mac. Models stay loaded in the background when this window closes.")
                .font(.callout).foregroundStyle(.secondary)
            if state.phase.isConnected, state.modelStatus?.model == nil {
                Text(state.models.contains(where: \.available)
                     ? "Pick a model from the menu above."
                     : "No model found. Put a GGUF file or MLX model folder in \(state.modelsDir ?? "the models folder"), or add one in Settings › Model.")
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
