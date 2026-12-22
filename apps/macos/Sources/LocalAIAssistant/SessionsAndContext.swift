import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Conversations: open, rename, delete one or all.
struct SessionMenu: View {
    @Bindable var state: AppState
    @State private var shown = false

    var body: some View {
        Button { shown.toggle() } label: {
            Image(systemName: "bubble.left.and.bubble.right").frame(width: 20, height: 20).contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(L("Conversations"))
        .accessibilityLabel(L("Conversations"))
        .accessibilityIdentifier("sessions.open")
        .disabled(!state.phase.isConnected)
        .popover(isPresented: $shown) { SessionList(state: state) { shown = false } }
    }

    static func title(_ session: ChatSessionInfo) -> String {
        if let title = session.title, !title.isEmpty { return title }
        return L("Chat · \(session.updatedAt.shown(date: .abbreviated, time: .shortened))")
    }
}

struct SessionList: View {
    @Bindable var state: AppState
    var close: () -> Void = {}
    @State private var deleting: UUID?
    @State private var deletingAll = false
    @State private var renaming: UUID?
    @State private var title = ""
    @State private var busy = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(L("Conversations")).font(.headline).padding(12)
            Divider()
            if state.sessions.isEmpty {
                Text(L("No conversations yet")).foregroundStyle(.secondary).padding(12)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(state.sessions) { session in
                            row(session)
                            Divider()
                        }
                    }
                }
                .frame(height: min(CGFloat(state.sessions.count) * 34 + 90, 300))
                Divider()
                footer
            }
        }
        .frame(width: 320)
        .disabled(busy)
        .task { await state.refreshSessions() }
    }

    @ViewBuilder private func row(_ session: ChatSessionInfo) -> some View {
        if renaming == session.id {
            HStack {
                TextField(L("Title"), text: $title)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { save(session.id) }
                    .accessibilityIdentifier("session.title")
                Button(L("Save")) { save(session.id) }
                Button(L("Cancel")) { renaming = nil }
            }
            .controlSize(.small).padding(8)
        } else if deleting == session.id {
            confirm(L("Delete this conversation?"),
                    L("Its messages and the memories that came only from it are erased. This cannot be undone.")) {
                await state.deleteSession(session.id)
            }
        } else {
            HStack(spacing: 6) {
                Button {
                    close()
                    Task { await state.switchSession(session.id) }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "checkmark").opacity(session.id == state.sessionID ? 1 : 0)
                        Text(SessionMenu.title(session)).lineLimit(1)
                        if session.localOnly {
                            Image(systemName: "lock.fill").font(.caption2).foregroundStyle(.secondary)
                                .help(L("Stays on this Mac")).accessibilityLabel(L("Stays on this Mac"))
                        }
                        Spacer(minLength: 0)
                    }
                    .contentShape(Rectangle())
                }
                Button { (title, renaming) = (session.title ?? "", session.id) } label: { Image(systemName: "pencil") }
                    .help(L("Rename conversation")).accessibilityLabel(L("Rename conversation"))
                Button { (deleting, deletingAll) = (session.id, false) } label: { Image(systemName: "trash") }
                    .help(L("Delete conversation")).accessibilityLabel(L("Delete conversation"))
                    .accessibilityIdentifier("session.delete")
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.primary)
            .padding(.horizontal, 10).padding(.vertical, 8)
        }
    }

    @ViewBuilder private var footer: some View {
        if deletingAll {
            confirm(L("Delete all conversations?"),
                    L("Every conversation and the memories that came only from them are erased. This cannot be undone.")) {
                await state.deleteAllSessions()
            }
        } else {
            Button(L("Delete all conversations…"), role: .destructive) { (deleting, deletingAll) = (nil, true) }
                .buttonStyle(.borderless).foregroundStyle(.red).padding(10)
                .accessibilityIdentifier("sessions.deleteAll")
        }
    }

    private func confirm(_ question: String, _ detail: String, _ delete: @escaping () async -> Void) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(question).font(.callout.weight(.semibold))
            Text(detail).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            HStack {
                if busy { ProgressView().controlSize(.small) }
                Spacer()
                Button(L("Cancel")) { (deleting, deletingAll) = (nil, false) }
                Button(L("Delete"), role: .destructive) {
                    busy = true
                    Task {
                        await delete()
                        (busy, deleting, deletingAll) = (false, nil, false)
                    }
                }
                .foregroundStyle(.red)
            }
            .controlSize(.small)
        }
        .padding(10)
        .background(Color.red.opacity(0.06))
    }

    private func save(_ id: UUID) {
        let value = title
        renaming = nil
        Task { await state.renameSession(id, title: value) }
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
                    .accessibilityLabel(L("Context window use"))
                    .accessibilityValue(L("\(Int(state.contextFill * 100)) percent"))
                Text("\(status.usedTokens.formatted()) / \(status.limitTokens.formatted())")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .help(Self.breakdown(status))
                if state.isConsolidating {
                    ProgressView().controlSize(.mini)
                } else {
                    Button(L("Consolidate")) { Task { await state.consolidateContext() } }
                        .buttonStyle(.borderless)
                        .font(.caption)
                        .disabled(state.isGenerating || status.liveMessages < 2)
                        .help(L("Summarize older turns and keep what matters as long-term memory"))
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
        return L("""
        System \(b.system) · Summary \(b.summary) · Handoff \(b.handoff) · Memories \(b.memories)
        Tools \(b.tools) · Screen \(b.screen) · History \(b.history) · Reserved for reply \(b.reserve)
        Level: \(stateText(status.level.rawValue)) (prepare at \(status.prepareTokens), urgent at \(status.urgentTokens))
        """)
    }
}
