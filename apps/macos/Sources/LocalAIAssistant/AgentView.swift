import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Agent tasks: start one, watch its steps stream in, resume interrupted ones, cancel running ones.
/// Tasks run in the core on their own; closing this window does not stop them.
struct AgentView: View {
    @Bindable var state: AppState
    @State private var goal = ""
    @State private var selectedTools: Set<String> = []
    @State private var maxSteps = 12
    @State private var useConversation = true
    @State private var selection: UUID?

    var body: some View {
        HSplitView {
            VStack(alignment: .leading, spacing: 0) {
                composer
                Divider()
                List(state.agentTasks, selection: $selection) { task in
                    AgentTaskRow(task: task).tag(task.id)
                }
                .accessibilityIdentifier("agent.tasks")
            }
            .frame(minWidth: 280, idealWidth: 320)
            detail.frame(minWidth: 340)
        }
        .frame(minWidth: 680, minHeight: 480)
        .onAppear {
            Task {
                await state.refreshAgents()
                if selectedTools.isEmpty { selectedTools = Set(state.agentTools.map(\.name)) }
            }
        }
        .onChange(of: selection) { _, id in
            if let id { Task { await state.loadAgentDetail(id) } }
        }
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 8) {
            TextField(L("What should the agent do?"), text: $goal, axis: .vertical)
                .lineLimit(2...5)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("agent.goal")
            DisclosureGroup(L("Tools (\(selectedTools.count) of \(state.agentTools.count))")) {
                ForEach(state.agentTools) { tool in
                    Toggle(isOn: Binding(
                        get: { selectedTools.contains(tool.name) },
                        set: { on in if on { selectedTools.insert(tool.name) } else { selectedTools.remove(tool.name) } }
                    )) {
                        VStack(alignment: .leading, spacing: 1) {
                            HStack(spacing: 4) {
                                Text(tool.name).font(.callout.monospaced())
                                if tool.irreversible {
                                    Text(L("cannot be undone")).font(.caption).foregroundStyle(.orange)
                                } else if tool.sideEffect {
                                    Text(L("writes")).font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            Text(toolText(tool.name, tool.description)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                        }
                    }
                    .toggleStyle(.checkbox)
                }
            }
            .font(.callout)
            HStack {
                Stepper(L("Max steps: \(maxSteps)"), value: $maxSteps, in: 1...100).font(.callout)
                Toggle(L("Use this chat"), isOn: $useConversation).toggleStyle(.checkbox).font(.callout)
                    .help(L("Run in the current conversation (the agent can read its working notes)"))
                Spacer()
                Button(L("Run")) { start() }
                    .keyboardShortcut(.return, modifiers: .command)
                    .disabled(!canRun)
            }
            if let error = state.lastError {
                ErrorBanner(message: error) { state.clearError() }
            }
        }
        .padding(10)
    }

    private var canRun: Bool {
        state.phase.isConnected && state.modelStatus?.model != nil && !selectedTools.isEmpty
            && !goal.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func start() {
        let text = goal
        let tools = selectedTools.sorted()
        let steps = maxSteps
        let inChat = useConversation
        Task {
            if let task = await state.runAgent(goal: text, tools: tools, maxSteps: steps, inCurrentSession: inChat) {
                goal = ""
                selection = task.id
            }
        }
    }

    @ViewBuilder private var detail: some View {
        if let id = selection, let task = state.agentTasks.first(where: { $0.id == id }) {
            AgentTaskDetailView(state: state, task: task)
        } else {
            Text(state.agentTasks.isEmpty ? L("No agent tasks yet") : L("Select a task"))
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }
}

struct AgentTaskRow: View {
    let task: AgentTaskRecord

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(task.goal).lineLimit(2)
            HStack(spacing: 6) {
                AgentStatusBadge(status: task.status)
                Text(L("\(task.stepCount) steps · \(task.toolCalls) tool calls"))
                Spacer()
                Text(task.updatedAt.shown(date: .omitted, time: .shortened))
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 2)
    }
}

struct AgentStatusBadge: View {
    let status: AgentTaskStatus

    var body: some View {
        Text(label)
            .font(.caption2.bold())
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .background(Capsule().fill(color.opacity(0.18)))
            .foregroundStyle(color)
    }

    private var label: String {
        switch status {
        case .waitingApproval: L("waiting for approval")
        default: stateText(status.rawValue)
        }
    }

    private var color: Color {
        switch status {
        case .queued, .running: .blue
        case .waitingApproval: .orange
        case .interrupted: .caution
        case .succeeded: .green
        case .failed: .red
        case .cancelled: .gray
        }
    }
}

struct AgentTaskDetailView: View {
    @Bindable var state: AppState
    let task: AgentTaskRecord

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                AgentStatusBadge(status: task.status)
                if task.tainted {
                    Label(L("read untrusted content"), systemImage: "exclamationmark.shield")
                        .font(.caption).foregroundStyle(.orange)
                        .help(L("Writes now need your approval"))
                }
                Spacer()
                if task.status.isActive {
                    Button(L("Cancel"), role: .destructive) { Task { await state.cancelAgent(task.id) } }
                }
                if task.status == .interrupted {
                    Button(L("Resume")) { Task { await state.resumeAgent(task.id) } }
                        .disabled(state.modelStatus?.model == nil)
                }
            }
            Text(task.goal).font(.headline).textSelection(.enabled)
            if task.status == .waitingApproval {
                Text(L("Waiting for your decision in the Task Dashboard.")).font(.caption).foregroundStyle(.orange)
            }
            if let answer = task.answer {
                GroupBox(L("Answer")) {
                    Text(answer).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            if let error = task.error {
                Text("\(task.errorCode ?? L("error")): \(coreText(error))").font(.caption).foregroundStyle(.red).textSelection(.enabled)
            }
            Divider()
            Text(L("Steps")).font(.subheadline.bold())
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 6) {
                    let live = state.agentSteps[task.id] ?? []
                    if !live.isEmpty {
                        ForEach(live, id: \.seq) { step in AgentStepRow(step: step) }
                    } else if let detail = state.agentDetail, detail.task.id == task.id {
                        ForEach(detail.steps, id: \.seq) { step in AgentStoredStepRow(step: step) }
                    } else {
                        Text(L("No steps yet")).foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(12)
    }
}

/// A step as it streams in (typed `AgentStepDetail`).
struct AgentStepRow: View {
    let step: AgentStepEventPayload

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 6) {
                Text("#\(step.seq)").font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
                Text(stateText(step.phase.rawValue)).font(.caption.bold())
                Text(stateText(step.status.rawValue)).font(.caption).foregroundStyle(step.status == .failed ? .red : .secondary)
                if let tool = step.detail.tool { Text(tool).font(.caption.monospaced()) }
                if step.detail.untrusted == true {
                    Image(systemName: "exclamationmark.shield").foregroundStyle(.orange).help(L("Untrusted content"))
                }
            }
            if let thought = step.detail.thought, !thought.isEmpty {
                Text(thought).font(.caption).foregroundStyle(.secondary).lineLimit(4)
            }
            if let arguments = step.detail.arguments, !arguments.isEmpty {
                Text(Self.render(arguments)).font(.caption2.monospaced()).lineLimit(4).textSelection(.enabled)
            }
            if let error = step.detail.error {
                Text("\(step.detail.errorCode ?? L("error")): \(coreText(error))").font(.caption).foregroundStyle(.red).lineLimit(3)
            }
            if let reason = step.detail.reason {
                Text(coreText(reason)).font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    static func render(_ arguments: [String: JSONValue]) -> String {
        guard let data = try? JSONEncoder().encode(arguments), let text = String(data: data, encoding: .utf8) else { return "" }
        return text
    }
}

/// A step from the stored record (agent.get), for tasks that ran while this window was closed.
struct AgentStoredStepRow: View {
    let step: AgentStepRecord

    var body: some View {
        HStack(spacing: 6) {
            Text("#\(step.seq)").font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
            Text(stateText(step.phase.rawValue)).font(.caption.bold())
            Text(stateText(step.status.rawValue)).font(.caption).foregroundStyle(step.status == .failed ? .red : .secondary)
            if let tool = step.tool { Text(tool).font(.caption.monospaced()) }
            if let code = step.errorCode { Text(code).font(.caption).foregroundStyle(.red) }
        }
    }
}
