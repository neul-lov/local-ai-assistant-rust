import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Conversation picker with rename (chat.sessions / chat.rename_session).
struct SessionMenu: View {
    @Bindable var state: AppState
    @State private var renaming = false
    @State private var title = ""

    var body: some View {
        Menu {
            if state.sessions.isEmpty { Text("No conversations yet") }
            ForEach(state.sessions.prefix(30)) { session in
                Button {
                    Task { await state.switchSession(session.id) }
                } label: {
                    if session.id == state.sessionID {
                        Label(Self.title(session), systemImage: "checkmark")
                    } else {
                        Text(Self.title(session))
                    }
                }
            }
            if state.sessionID != nil {
                Divider()
                Button("Rename this conversation…") {
                    title = state.currentSession?.title ?? ""
                    renaming = true
                }
            }
        } label: {
            Image(systemName: "bubble.left.and.bubble.right")
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .help("Conversations")
        .disabled(!state.phase.isConnected)
        .onAppear { Task { await state.refreshSessions() } }
        .popover(isPresented: $renaming) {
            VStack(alignment: .leading, spacing: 8) {
                Text("Rename conversation").font(.headline)
                TextField("Title", text: $title)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 240)
                    .onSubmit(save)
                    .accessibilityIdentifier("session.title")
                HStack {
                    Spacer()
                    Button("Cancel") { renaming = false }
                    Button("Save", action: save).keyboardShortcut(.defaultAction)
                }
            }
            .padding(12)
        }
    }

    private func save() {
        guard let id = state.sessionID else { return }
        let value = title
        renaming = false
        Task { await state.renameSession(id, title: value) }
    }

    static func title(_ session: ChatSessionInfo) -> String {
        if let title = session.title, !title.isEmpty { return title }
        return "Chat · \(session.updatedAt.formatted(date: .abbreviated, time: .shortened))"
    }
}

/// How full the model's context window is, with a manual consolidate button.
struct ContextGauge: View {
    @Bindable var state: AppState

    var body: some View {
        if let status = state.contextStatus {
            HStack(spacing: 8) {
                ProgressView(value: state.contextFill)
                    .tint(Self.color(status.level))
                    .frame(maxWidth: .infinity)
                    .accessibilityLabel("Context window use")
                    .accessibilityValue("\(Int(state.contextFill * 100)) percent")
                Text("\(status.usedTokens.formatted()) / \(status.limitTokens.formatted())")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .help(Self.breakdown(status))
                if state.isConsolidating {
                    ProgressView().controlSize(.mini)
                } else {
                    Button("Consolidate") { Task { await state.consolidateContext() } }
                        .buttonStyle(.borderless)
                        .font(.caption2)
                        .disabled(state.isGenerating || status.liveMessages < 2)
                        .help("Summarize older turns and keep what matters as long-term memory")
                }
            }
            .padding(.horizontal, 12)
            .padding(.bottom, 6)
        }
    }

    static func color(_ level: ContextLevel) -> Color {
        switch level {
        case .ok: .green
        case .prepare: .caution
        case .urgent: .orange
        case .over: .red
        }
    }

    static func breakdown(_ status: ContextStatus) -> String {
        let b = status.breakdown
        return """
        System \(b.system) · Summary \(b.summary) · Handoff \(b.handoff) · Memories \(b.memories)
        Tools \(b.tools) · Screen \(b.screen) · History \(b.history) · Reserved for reply \(b.reserve)
        Level: \(status.level.rawValue) (prepare at \(status.prepareTokens), urgent at \(status.urgentTokens))
        """
    }
}
