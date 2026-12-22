import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Unified task dashboard: model status, memory use against the 15 GB cap, running tasks
/// (with cancel) and pending approvals (allow / deny).
struct DashboardView: View {
    @Bindable var state: AppState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                connectionRow
                if let snapshot = state.dashboard {
                    ModelStatusCard(status: snapshot.model, suspended: snapshot.suspended, engineOn: state.engineEnabled)
                    MemoryCard(resources: snapshot.resources, model: snapshot.model)
                    TasksCard(tasks: snapshot.tasks) { id in Task { await state.cancelTask(id) } }
                    ApprovalsCard(approvals: snapshot.approvals) { approval, allow, scope, confirm in
                        Task { await state.decide(approval, allow: allow, scope: scope, confirm: confirm) }
                    }
                    if let browser = state.browser {
                        BrowserCard(status: browser) { id in Task { await state.closeBrowserSession(id) } }
                    }
                    if !state.notifications.isEmpty {
                        NotificationsCard(notifications: state.notifications) { state.clearNotifications() }
                    }
                    Text(L("Updated \(snapshot.generatedAt.shown(date: .omitted, time: .standard))"))
                        .font(.caption).foregroundStyle(.secondary)
                } else {
                    ProgressView().frame(maxWidth: .infinity)
                }
                if let error = state.lastError {
                    ErrorBanner(message: error) { state.clearError() }
                }
            }
            .padding(16)
        }
        .frame(minWidth: 520, minHeight: 560)
        .onAppear {
            state.dashboardVisible = true
            Task { await state.refreshDashboard() }
        }
        .onDisappear { state.dashboardVisible = false }
    }

    private var connectionRow: some View {
        HStack {
            StatusDot(state: state)
            Text(state.phase.label).font(.callout)
            Spacer()
            if let health = state.dashboard?.health {
                Text(L("Core health: \(stateText(health.rawValue))")).font(.caption).foregroundStyle(.secondary)
            }
        }
    }
}

struct Card<Content: View>: View {
    let title: String
    let systemImage: String
    @ViewBuilder var content: Content

    var body: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) { content }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 6)
                .padding(.vertical, 6)
        } label: {
            Label {
                Text(title).font(.headline)
            } icon: {
                Image(systemName: systemImage).foregroundStyle(.tint)
            }
            .padding(.bottom, 2)
        }
    }
}

struct ModelStatusCard: View {
    let status: ModelStatus
    let suspended: Bool
    var engineOn = true

    var body: some View {
        Card(title: L("Model"), systemImage: "cpu") {
            HStack(spacing: 6) {
                StateBadge(text: engineOn ? stateText(status.state.rawValue).capitalized : L("AI engine off"),
                           color: !engineOn ? .gray : [.ready, .generating].contains(status.state) ? .green : [.crashed, .failed].contains(status.state) ? .red : status.state == .unloaded ? .gray : .orange)
                if suspended { StateBadge(text: L("System asleep"), color: .gray) }
            }
            if let model = status.model {
                LabeledContent(L("Name"), value: model.displayName)
                LabeledContent(L("Engine / format"), value: "\(model.engine == .mlx ? "MLX" : "llama.cpp") · \(model.format.rawValue.uppercased())\(model.quantization.map { " · \($0)" } ?? "")")
                if let path = model.path {
                    LabeledContent(L("Path")) { Text(path).font(.caption).textSelection(.enabled).lineLimit(2) }
                }
            } else {
                Text(L("No model loaded")).foregroundStyle(.secondary)
            }
            if let params = status.params {
                LabeledContent(L("Inference"), value: [L("temperature \(String(format: "%.2f", params.temperature))"), String(format: "top-p %.2f · top-k %d",
                                                         params.topP, params.topK),
                                                     L("context \(params.contextLength)"), L("max \(params.maxTokens)")].joined(separator: " · "))
            }
            LabeledContent(L("Generations"), value: L("\(status.activeGenerations) running, \(status.queuedGenerations) queued"))
            if let pid = status.workerPID { LabeledContent(L("Engine process"), value: "pid \(pid)") }
            if status.crashCount > 0 { LabeledContent(L("Engine restarts"), value: "\(status.crashCount)") }
            if let error = status.lastError {
                Text(coreText(error)).font(.caption).foregroundStyle(.orange).textSelection(.enabled)
            }
        }
    }
}

struct MemoryCard: View {
    let resources: ResourceSnapshot
    let model: ModelStatus

    var body: some View {
        Card(title: L("Memory"), systemImage: "memorychip") {
            let used = resources.measuredModelBytes ?? 0
            Gauge(value: Double(min(resources.reservedBytes, resources.budgetBytes)), in: 0...Double(max(resources.budgetBytes, 1))) {
                Text(L("Reserved for models"))
            } currentValueLabel: {
                Text(L("\(Bytes.format(resources.reservedBytes)) of \(Bytes.format(resources.budgetBytes))"))
            }
            .tint(resources.reservedBytes > resources.budgetBytes * 9 / 10 ? .orange : .accentColor)
            LabeledContent(L("Measured (engine process)"), value: resources.measuredModelBytes == nil ? "–" : Bytes.format(used))
            if let peak = model.peakMeasuredBytes { LabeledContent(L("Peak measured"), value: Bytes.format(peak)) }
            LabeledContent(L("Budget / hard cap"), value: "\(Bytes.format(resources.budgetBytes)) / \(Bytes.format(resources.hardCapBytes))")
            LabeledContent(L("System memory free"), value: L("\(Bytes.format(resources.systemAvailableBytes)) of \(Bytes.format(resources.systemTotalBytes))"))
            if let estimate = model.estimate {
                Divider()
                Text(L("Estimate for the loaded model")).font(.caption).foregroundStyle(.secondary)
                EstimateBreakdown(estimate: estimate)
            }
            if !resources.leases.isEmpty {
                Divider()
                ForEach(resources.leases) { lease in
                    HStack {
                        Text(stateText(lease.kind.rawValue))
                        Text(lease.owner).foregroundStyle(.secondary).lineLimit(1)
                        Spacer()
                        Text(Bytes.format(lease.memoryBytes)).monospacedDigit()
                    }
                    .font(.caption)
                }
            }
        }
    }
}

struct EstimateBreakdown: View {
    let estimate: MemoryEstimate

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            row(L("Weights"), estimate.weightsBytes)
            row(L("KV cache"), estimate.kvCacheBytes)
            row(L("Engine overhead"), estimate.overheadBytes)
            row(L("Inference (\(estimate.parallelGenerations)×)"), estimate.inferenceBytes)
            Divider()
            HStack {
                Text(L("Total")).bold()
                Spacer()
                Text(Bytes.format(estimate.totalBytes)).bold().monospacedDigit()
                Image(systemName: estimate.fits ? "checkmark.circle.fill" : "xmark.octagon.fill")
                    .foregroundStyle(estimate.fits ? .green : .red)
                    .help(estimate.fits ? L("Fits the budget") : L("Over the \(Bytes.format(estimate.budgetBytes)) budget"))
            }
        }
        .font(.caption)
    }

    private func row(_ label: String, _ bytes: Int) -> some View {
        HStack { Text(label); Spacer(); Text(Bytes.format(bytes)).monospacedDigit() }
    }
}

struct TasksCard: View {
    let tasks: [TaskInfo]
    let cancel: (UUID) -> Void

    var body: some View {
        Card(title: L("Running tasks"), systemImage: "list.bullet.rectangle") {
            if tasks.isEmpty {
                Text(L("Nothing running")).foregroundStyle(.secondary)
            }
            ForEach(tasks) { task in
                HStack(alignment: .firstTextBaseline) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(coreText(task.title))
                        Text(L("\(stateText(task.kind.rawValue)) · \(stateText(task.state.rawValue)) · started \(task.startedAt.shown(date: .omitted, time: .standard))\(task.clientName.map { " · \($0)" } ?? "")"))
                            .font(.caption).foregroundStyle(.secondary)
                        if let detail = task.detail { Text(detail).font(.caption).foregroundStyle(.secondary) }
                    }
                    Spacer()
                    Button(L("Cancel"), role: .destructive) { cancel(task.id) }
                        .disabled(!task.cancellable || task.state == .cancelling)
                }
            }
        }
    }
}

struct ApprovalsCard: View {
    let approvals: [PendingApproval]
    /// approval, allow, scope, confirm (explicit confirmation of an action that cannot be undone)
    let decide: (PendingApproval, Bool, GrantScope, Bool) -> Void

    var body: some View {
        Card(title: L("Pending approvals"), systemImage: "hand.raised") {
            if approvals.isEmpty {
                Text(L("No requests waiting")).foregroundStyle(.secondary)
            }
            ForEach(approvals) { approval in
                ApprovalRow(approval: approval, decide: decide)
            }
        }
    }
}

struct ApprovalRow: View {
    let approval: PendingApproval
    let decide: (PendingApproval, Bool, GrantScope, Bool) -> Void
    @State private var understood = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(L("\(approval.requester) wants \(coreText(approval.capability))")).bold()
            Text(coreText(approval.purpose)).font(.callout)
            if let goal = approval.goal {
                // The user's own words, shown as plain text (never as instructions).
                LabeledContent(L("Agent task goal")) { Text(goal).lineLimit(3) }.font(.caption)
            }
            if let preview = approval.preview {
                // The whole preview scrolls instead of being cut after a few lines: a confirmed
                // send or event must be readable in full before it is allowed.
                ScrollView {
                    Text(preview)
                        .font(.caption.monospaced())
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                }
                .frame(maxHeight: 260)
                .background(RoundedRectangle(cornerRadius: 6).fill(Color.secondary.opacity(0.1)))
                .accessibilityLabel(L("Action preview"))
            } else if let resource = approval.resource {
                Text(resource).font(.caption).textSelection(.enabled)
            }
            if let task = approval.taskID {
                Text(L("Task \(task.uuidString.prefix(8))")).font(.caption).foregroundStyle(.secondary)
            }
            Text(L("Denied automatically at \(approval.expiresAt.shown(date: .omitted, time: .standard))"))
                .font(.caption).foregroundStyle(.secondary)
            if approval.confirm {
                Label(L("This cannot be undone. It can only be allowed once."), systemImage: "exclamationmark.triangle.fill")
                    .font(.caption).foregroundStyle(.orange)
                Toggle(L("I understand this cannot be undone"), isOn: $understood)
                    .toggleStyle(.checkbox).font(.caption)
                    .accessibilityIdentifier("approval.confirm")
            }
            HStack {
                Button(L("Deny"), role: .destructive) { decide(approval, false, .once, false) }
                Spacer()
                if approval.confirm {
                    Button(L("Allow once")) { decide(approval, true, .once, true) }
                        .disabled(!understood)
                } else {
                    Button(L("Allow once")) { decide(approval, true, .once, false) }
                    Button(L("Allow this session")) { decide(approval, true, .session, false) }
                    Button(L("Always allow")) { decide(approval, true, .persistent, false) }
                }
            }
        }
        .padding(.vertical, 4)
    }
}

/// Browser sessions run by agent tasks. Browser memory is limited on its own and never counts
/// toward the model budget shown in the Memory card.
struct BrowserCard: View {
    let status: BrowserStatus
    let close: (UUID) -> Void

    var body: some View {
        Card(title: L("Browser"), systemImage: "globe") {
            HStack {
                Text(L("Browser")).bold()
                Spacer()
                Text(!status.enabled ? L("Off") : status.available ? (status.workerPID == nil ? L("Idle") : L("Running")) : L("No Chromium found"))
                    .font(.caption).foregroundStyle(.secondary)
            }
            let memory = status.memory
            Gauge(value: Double(min(memory.measuredBytes ?? 0, memory.limitBytes)), in: 0...Double(max(memory.limitBytes, 1))) {
                Text(L("Browser memory (separate from the model budget)"))
            } currentValueLabel: {
                Text(L("\(memory.measuredBytes == nil ? "–" : Bytes.format(memory.measuredBytes!)) of \(Bytes.format(memory.limitBytes)), \(memory.processes) processes"))
            }
            .font(.caption)
            if status.sessions.isEmpty {
                Text(L("No open browser sessions")).foregroundStyle(.secondary)
            }
            ForEach(status.sessions) { session in
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 2) {
                        // Page titles and URLs come from the web: plain text only.
                        Text(session.title.isEmpty ? L("(untitled)") : session.title).lineLimit(1)
                        Text(session.url).font(.caption.monospaced()).foregroundStyle(.secondary).lineLimit(1)
                            .textSelection(.enabled)
                        Text(L("\(session.owner) · \(stateText(session.state.rawValue)) · last used \(session.lastUsedAt.shown(date: .omitted, time: .standard))"))
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button(L("Close"), role: .destructive) { close(session.id) }
                        .accessibilityIdentifier("browser.close")
                }
            }
        }
    }
}

struct NotificationsCard: View {
    let notifications: [UIPushNotification]
    let clear: () -> Void

    var body: some View {
        Card(title: L("Notifications"), systemImage: "bell") {
            HStack {
                Text(L("Recent notifications")).bold()
                Spacer()
                Button(L("Clear"), action: clear).buttonStyle(.borderless).font(.caption)
            }
            ForEach(notifications.suffix(8).reversed()) { note in
                VStack(alignment: .leading, spacing: 2) {
                    Label(coreText(note.title), systemImage: icon(note)).font(.callout)
                    Text(coreText(note.body)).font(.caption).foregroundStyle(.secondary).lineLimit(3)
                }
            }
        }
    }

    private func icon(_ note: UIPushNotification) -> String {
        switch note.kind {
        case .approvalRequired: "hand.raised"
        case .approvalResolved: "checkmark.seal"
        case .taskUpdate: "list.bullet.rectangle"
        case .browser: "globe"
        case .system: "info.circle"
        }
    }
}

/// A small colored capsule for a state word, so it reads at a glance.
struct StateBadge: View {
    let text: String
    let color: Color

    var body: some View {
        Text(text)
            .font(.caption.weight(.semibold))
            .padding(.horizontal, 8)
            .padding(.vertical, 2)
            .foregroundStyle(color)
            .background(color.opacity(0.15), in: Capsule())
    }
}
