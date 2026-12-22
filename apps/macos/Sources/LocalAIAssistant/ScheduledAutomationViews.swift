import AppKit
import LAIAssistantKit
import LAICoreClient
import SwiftUI

// Phase 7 UI: the Scheduled tasks tab (full management: create, edit, pause/resume, cancel and
// run history) and the Automation tab (macOS permissions, user-activity pause, the fixed
// allowlist of actions, shortcuts). Every button calls the core; there are no local-only stubs.

// MARK: - helpers

enum TaskEditorMode: Identifiable {
    case create
    case edit(ScheduledTask)

    var id: String {
        switch self {
        case .create: "create"
        case .edit(let task): task.id.uuidString
        }
    }
}

func schedulerKindTitle(_ kind: String, kinds: [TaskKindInfo] = []) -> String {
    if let match = kinds.first(where: { $0.id == kind }) { return coreText(match.title) }
    switch kind {
    case "agent_goal": return L("Agent goal")
    case "backup": return L("Database backup")
    case "reminder": return L("Reminder")
    default: return kind
    }
}

func describeInterval(_ seconds: Int) -> String {
    if seconds % 86400 == 0 { return seconds == 86400 ? L("day") : L("\(seconds / 86400) days") }
    if seconds % 3600 == 0 { return L("\(seconds / 3600) h") }
    if seconds % 60 == 0 { return L("\(seconds / 60) min") }
    return L("\(seconds) s")
}

func describeTrigger(_ trigger: TaskTrigger) -> String {
    if let at = trigger.runAt {
        return L("Once at \(at.shown(date: .abbreviated, time: .shortened))")
    }
    if let seconds = trigger.intervalSeconds {
        return L("Every \(describeInterval(seconds))")
    }
    if let cron = trigger.cron {
        return L("Cron “\(cron)” (\(trigger.timezone))")
    }
    return "—"
}

func describeResult(_ value: JSONValue) -> String {
    switch value {
    case .null: return "—"
    case .string(let s): return s
    case .bool(let b): return b ? L("yes") : L("no")
    case .number(let n): return n.rounded() == n ? String(Int(n)) : String(n)
    case .array(let a): return L("\(a.count) item(s)")
    case .object(let o):
        if let answer = o["answer"]?.stringValue, !answer.isEmpty { return answer }
        if o["notified"]?.boolValue == true { return L("Notification posted") }
        if let path = o["path"]?.stringValue { return path }
        if let title = o["title"]?.stringValue, o["note_id"] != nil { return L("Note “\(title)”") }
        return o.keys.sorted().map { "\($0): \(describeResult(o[$0] ?? .null))" }.joined(separator: ", ")
    }
}

// MARK: - Scheduled tasks tab

struct ScheduledTasksTab: View {
    @Bindable var state: AppState
    @State private var editor: TaskEditorMode?
    @State private var runsTask: ScheduledTask?
    @State private var taskToCancel: ScheduledTask?

    var body: some View {
        Form {
            Section {
                SettingToggle(state: state, key: "scheduler.enabled", title: L("Run scheduled tasks"))
                SettingInt(state: state, key: "scheduler.max_concurrent_tasks", title: L("At the same time"), range: 1...4)
                SettingToggle(state: state, key: "scheduler.run_on_battery", title: L("Run on battery power"))
            } footer: {
                Text(L("When off, scheduling stops but tasks are kept. On battery power with “Run on battery power” off, repeating tasks record the slot as skipped and move on, and one-shot tasks wait until the Mac is on power or they expire. Tasks running now are in the dashboard."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                HStack {
                    Text(L("Your tasks")).font(.headline)
                    Spacer()
                    Button {
                        editor = .create
                    } label: {
                        Label(L("New task"), systemImage: "plus")
                    }
                }
                if state.schedulerTasks.isEmpty {
                    Text(L("No scheduled tasks yet. Create a reminder, a database backup, or an agent goal that runs once or on a schedule."))
                        .font(.callout).foregroundStyle(.secondary)
                }
                ForEach(state.schedulerTasks) { task in
                    ScheduledTaskRow(
                        state: state, task: task,
                        onEdit: { editor = .edit(task) },
                        onRuns: { runsTask = task },
                        onCancel: { taskToCancel = task }
                    )
                }
            }
        }
        .formStyle(.grouped)
        .task { await state.refreshScheduler() }
        .sheet(item: $editor) { mode in
            TaskEditorSheet(state: state, mode: mode) {
                Task { await state.refreshScheduler() }
            }
        }
        .sheet(item: $runsTask) { task in
            TaskRunsSheet(state: state, task: task)
        }
        .confirmationDialog(
            L("Cancel this task?"),
            isPresented: Binding(
                get: { taskToCancel != nil },
                set: { if !$0 { taskToCancel = nil } }
            )
        ) {
            Button(L("Cancel task"), role: .destructive) {
                if let task = taskToCancel {
                    Task { _ = await state.cancelScheduledTask(task.id) }
                }
                taskToCancel = nil
            }
            Button(L("Keep"), role: .cancel) { taskToCancel = nil }
        } message: {
            Text(L("“\(taskToCancel?.spec.name ?? "")” will not run again and a run in progress is stopped. This cannot be undone."))
        }
    }
}

private struct ScheduledTaskRow: View {
    let state: AppState
    let task: ScheduledTask
    let onEdit: () -> Void
    let onRuns: () -> Void
    let onCancel: () -> Void

    private var statusText: String {
        if task.paused { return L("Paused") }
        return stateText(task.status.rawValue)
    }

    private var statusColor: Color {
        switch task.status {
        case .failed, .interrupted: return .red
        case .running: return .blue
        case .paused: return .orange
        case .cancelled: return .secondary
        default: return .green
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(task.spec.name).font(.headline)
                Spacer()
                Text(statusText.capitalized).font(.caption).foregroundStyle(statusColor)
            }
            Text(L("\(schedulerKindTitle(task.spec.kind, kinds: state.schedulerKinds)) · \(describeTrigger(task.spec.trigger)) · priority \(task.spec.priority)"))
                .font(.caption).foregroundStyle(.secondary)
            Text(nextRunLine).font(.caption).foregroundStyle(.secondary)
            if let error = task.lastError {
                Text(L("Last error: \(coreText(error))")).font(.caption).foregroundStyle(.red).lineLimit(2)
            }
            HStack {
                if task.status != .cancelled {
                    Button(task.paused ? L("Resume") : L("Pause")) {
                        Task { _ = await state.setScheduledTaskPaused(task, paused: !task.paused) }
                    }
                    Button(L("Edit"), action: onEdit)
                }
                Button(L("Runs"), action: onRuns)
                Spacer()
                if task.status != .cancelled {
                    Button(L("Cancel"), role: .destructive, action: onCancel)
                }
            }
            .buttonStyle(.borderless)
        }
        .padding(.vertical, 2)
    }

    private var nextRunLine: String {
        var parts: [String] = []
        if let next = task.nextRunAt, task.status != .cancelled && !task.paused {
            parts.append(L("Next: \(next.shown(date: .abbreviated, time: .shortened))"))
        }
        if let last = task.lastRunAt {
            parts.append(L("Last: \(last.shown(date: .abbreviated, time: .shortened))"))
        }
        parts.append(L("Runs: \(task.runCount)"))
        return parts.joined(separator: " · ")
    }
}

// MARK: - Editor draft

private enum TriggerKind: String, CaseIterable, Identifiable {
    case once, interval, cron

    var id: String { rawValue }
    var title: String {
        switch self {
        case .once: L("Once")
        case .interval: L("Every interval")
        case .cron: L("Cron")
        }
    }
}

private struct DraftError: Error {
    let message: String
}

private struct TaskDraft {
    var name = ""
    var kind = "reminder"
    // reminder
    var reminderTitle = ""
    var reminderBody = ""
    // agent_goal
    var goal = ""
    var sessionID = ""
    var allowedTools = ""
    var limitSteps = false
    var maxSteps = 20
    // trigger
    var triggerKind: TriggerKind = .once
    var runAt = Date().addingTimeInterval(3600)
    var intervalSeconds = 3600
    var cron = "0 9 * * *"
    var timezone = "Asia/Seoul"
    // options
    var priority = 3
    var paused = false
    var expiresOn = false
    var expiresAt = Date().addingTimeInterval(7 * 86400)
    /// Whether the stored task already had an expiry (turning the toggle off must clear it).
    var hadExpiresAt = false
    var maxAttempts = 3
    var backoffSeconds = 60
    var maxRuntimeSeconds = 600
    var idempotencyKey = ""

    init(task: ScheduledTask?) {
        guard let task else { return }
        let spec = task.spec
        name = spec.name
        kind = spec.kind
        switch spec.kind {
        case "reminder":
            if case .string(let title)? = spec.arguments["title"] { reminderTitle = title }
            if case .string(let body)? = spec.arguments["body"] { reminderBody = body }
        case "agent_goal":
            if case .string(let value)? = spec.arguments["goal"] { goal = value }
            if case .string(let value)? = spec.arguments["session_id"] { sessionID = value }
            if case .array(let tools)? = spec.arguments["allowed_tools"] {
                allowedTools = tools.compactMap(\.stringValue).joined(separator: ", ")
            }
            if case .number(let steps)? = spec.arguments["max_steps"] {
                limitSteps = true
                maxSteps = Int(steps)
            }
        default:
            break
        }
        if let at = spec.trigger.runAt {
            triggerKind = .once
            runAt = max(at, Date().addingTimeInterval(60))
        } else if let seconds = spec.trigger.intervalSeconds {
            triggerKind = .interval
            intervalSeconds = seconds
        } else if let expression = spec.trigger.cron {
            triggerKind = .cron
            cron = expression
        }
        timezone = spec.trigger.timezone
        priority = spec.priority
        paused = task.paused
        if let expires = spec.expiresAt {
            expiresOn = true
            expiresAt = expires
            hadExpiresAt = true
        }
        maxAttempts = spec.retry.maxAttempts
        backoffSeconds = spec.retry.backoffSeconds
        maxRuntimeSeconds = spec.maxRuntimeSeconds
        idempotencyKey = spec.idempotencyKey ?? ""
    }

    var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    func trigger() throws -> TaskTrigger {
        switch triggerKind {
        case .once:
            guard runAt > Date() else { throw DraftError(message: L("Pick a time in the future.")) }
            return TaskTrigger(runAt: runAt)
        case .interval:
            guard (1...31_536_000).contains(intervalSeconds) else {
                throw DraftError(message: L("Interval must be between 1 second and 1 year."))
            }
            return TaskTrigger(intervalSeconds: intervalSeconds)
        case .cron:
            let parts = cron.split(whereSeparator: { $0.isWhitespace })
            guard parts.count == 5 else {
                throw DraftError(message: L("A cron expression needs 5 fields: minute hour day-of-month month day-of-week."))
            }
            guard !timezone.trimmingCharacters(in: .whitespaces).isEmpty else {
                throw DraftError(message: L("Enter an IANA time zone such as Asia/Seoul."))
            }
            return TaskTrigger(cron: cron.trimmingCharacters(in: .whitespaces), timezone: timezone.trimmingCharacters(in: .whitespaces))
        }
    }

    func arguments() throws -> [String: JSONValue] {
        switch kind {
        case "reminder":
            let title = reminderTitle.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !title.isEmpty else { throw DraftError(message: L("Enter a reminder title.")) }
            guard title.count <= 200 else { throw DraftError(message: L("The title must be at most 200 characters.")) }
            guard reminderBody.count <= 1000 else { throw DraftError(message: L("The body must be at most 1000 characters.")) }
            return ["title": .string(title), "body": .string(reminderBody)]
        case "agent_goal":
            let trimmed = goal.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { throw DraftError(message: L("Enter the goal for the agent task.")) }
            guard trimmed.count <= 4000 else { throw DraftError(message: L("The goal must be at most 4000 characters.")) }
            var args: [String: JSONValue] = ["goal": .string(trimmed)]
            let session = sessionID.trimmingCharacters(in: .whitespacesAndNewlines)
            if !session.isEmpty {
                guard UUID(uuidString: session) != nil else {
                    throw DraftError(message: L("The session id must be a UUID, or left empty."))
                }
                args["session_id"] = .string(session.lowercased())
            }
            let tools = allowedTools
                .split(separator: ",")
                .map { $0.trimmingCharacters(in: .whitespaces) }
                .filter { !$0.isEmpty }
            if !tools.isEmpty {
                guard tools.count <= 32 else { throw DraftError(message: L("List at most 32 tools.")) }
                args["allowed_tools"] = .array(tools.map { .string($0) })
            }
            if limitSteps {
                guard (1...100).contains(maxSteps) else {
                    throw DraftError(message: L("Steps must be between 1 and 100."))
                }
                args["max_steps"] = .number(Double(maxSteps))
            }
            return args
        case "backup":
            return [:]
        default:
            throw DraftError(message: L("Choose a task kind."))
        }
    }

    func spec() throws -> TaskSpec {
        guard !trimmedName.isEmpty, trimmedName.count <= 128 else {
            throw DraftError(message: L("Enter a name (at most 128 characters)."))
        }
        guard (1...5).contains(priority) else { throw DraftError(message: L("Priority must be 1–5.")) }
        guard (1...5).contains(maxAttempts) else { throw DraftError(message: L("Attempts must be 1–5.")) }
        guard (0...86_400).contains(backoffSeconds) else { throw DraftError(message: L("Backoff must be 0–86400 seconds.")) }
        guard maxRuntimeSeconds > 0 else { throw DraftError(message: L("The runtime limit must be positive.")) }
        let key = idempotencyKey.trimmingCharacters(in: .whitespacesAndNewlines)
        return TaskSpec(
            name: trimmedName,
            kind: kind,
            trigger: try trigger(),
            arguments: try arguments(),
            maxRuntimeSeconds: maxRuntimeSeconds,
            expiresAt: expiresOn ? expiresAt : nil,
            priority: priority,
            enabled: !paused,
            retry: RetryPolicy(maxAttempts: maxAttempts, backoffSeconds: backoffSeconds),
            idempotencyKey: key.isEmpty ? nil : key
        )
    }

    func update(taskID: UUID) throws -> TaskUpdate {
        let base = try spec()
        return TaskUpdate(
            taskID: taskID,
            name: base.name,
            trigger: base.trigger,
            arguments: base.arguments,
            priority: base.priority,
            paused: paused,
            expiresAt: expiresOn ? expiresAt : nil,
            clearExpiresAt: (!expiresOn && hadExpiresAt) ? true : nil,
            retry: base.retry,
            maxRuntimeSeconds: base.maxRuntimeSeconds
        )
    }
}

// MARK: - Task editor sheet

private struct TaskEditorSheet: View {
    let state: AppState
    let mode: TaskEditorMode
    let onSaved: () -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var draft: TaskDraft
    @State private var error: String?
    @State private var saving = false

    init(state: AppState, mode: TaskEditorMode, onSaved: @escaping () -> Void) {
        self.state = state
        self.mode = mode
        self.onSaved = onSaved
        switch mode {
        case .create: _draft = State(initialValue: TaskDraft(task: nil))
        case .edit(let task): _draft = State(initialValue: TaskDraft(task: task))
        }
    }

    private var editingTaskID: UUID? {
        if case .edit(let task) = mode { return task.id }
        return nil
    }

    private var kindOptions: [(id: String, title: String)] {
        if state.schedulerKinds.isEmpty {
            return ["reminder", "backup", "agent_goal"].map { ($0, schedulerKindTitle($0)) }
        }
        return state.schedulerKinds.map { ($0.id, coreText($0.title)) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text(editingTaskID == nil ? L("New scheduled task") : L("Edit scheduled task")).font(.title3.bold())
                Spacer()
            }
            .padding([.horizontal, .top], 16)
            Form {
                Section(L("Task")) {
                    TextField(L("Name"), text: $draft.name)
                    Picker(L("Kind"), selection: $draft.kind) {
                        ForEach(kindOptions, id: \.id) { option in
                            Text(option.title).tag(option.id)
                        }
                    }
                    .disabled(editingTaskID != nil)
                    kindFields
                }
                Section {
                    Picker(L("Runs"), selection: $draft.triggerKind) {
                        ForEach(TriggerKind.allCases) { kind in
                            Text(kind.title).tag(kind)
                        }
                    }
                    .pickerStyle(.segmented)
                    triggerFields
                } header: {
                    Text(L("When"))
                } footer: {
                    Text(L("Missed slots are not replayed: after a restart or a long sleep the next occurrence after now runs. A slot that already ran is never run twice."))
                        .font(.caption).foregroundStyle(.secondary)
                }
                Section(L("Options")) {
                    Picker(L("Priority"), selection: $draft.priority) {
                        ForEach(1...5, id: \.self) { value in Text("\(value)").tag(value) }
                    }
                    Toggle(L("Start paused"), isOn: $draft.paused)
                    Toggle(L("Expires"), isOn: $draft.expiresOn)
                    if draft.expiresOn {
                        DatePicker(L("Expires at"), selection: $draft.expiresAt, displayedComponents: [.date, .hourAndMinute])
                    }
                    Stepper(L("Attempts: \(draft.maxAttempts)"), value: $draft.maxAttempts, in: 1...5)
                    Stepper(L("Wait between attempts: \(draft.backoffSeconds) s"), value: $draft.backoffSeconds, in: 0...3600, step: 10)
                    Stepper(L("Runtime limit: \(draft.maxRuntimeSeconds) s"), value: $draft.maxRuntimeSeconds, in: 5...86_400, step: 5)
                    if editingTaskID == nil {
                        TextField(L("Idempotency key (optional)"), text: $draft.idempotencyKey)
                    }
                }
                if let error {
                    Section {
                        Text(error).font(.callout).foregroundStyle(.red)
                    }
                }
            }
            .formStyle(.grouped)
            HStack {
                Spacer()
                Button(L("Cancel")) { dismiss() }
                Button(saving ? L("Saving…") : L("Save")) { save() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving || draft.trimmedName.isEmpty)
            }
            .padding(16)
        }
        .frame(width: 540, height: 640)
    }

    @ViewBuilder
    private var kindFields: some View {
        switch draft.kind {
        case "reminder":
            TextField(L("Reminder title"), text: $draft.reminderTitle)
            TextField(L("Body (optional)"), text: $draft.reminderBody, axis: .vertical).lineLimit(2...4)
            Text(L("Shown as a notification in the app at the scheduled time."))
                .font(.caption).foregroundStyle(.secondary)
        case "agent_goal":
            TextField(L("Goal"), text: $draft.goal, axis: .vertical).lineLimit(2...5)
            Text(L("The agent runs this on its own. Any tool with side effects still asks for your approval; a scheduled task cannot approve anything by itself, so those steps fail safely."))
                .font(.caption).foregroundStyle(.secondary)
            TextField(L("Session id (optional UUID)"), text: $draft.sessionID)
            TextField(L("Allowed tools, comma separated (optional)"), text: $draft.allowedTools)
            Toggle(L("Limit steps"), isOn: $draft.limitSteps)
            if draft.limitSteps {
                Stepper(L("Max steps: \(draft.maxSteps)"), value: $draft.maxSteps, in: 1...100)
            }
        case "backup":
            Text(L("Creates a verified backup of the assistant's SQLite database. No options."))
                .font(.caption).foregroundStyle(.secondary)
        default:
            Text(L("Unknown task kind.")).foregroundStyle(.red)
        }
    }

    @ViewBuilder
    private var triggerFields: some View {
        switch draft.triggerKind {
        case .once:
            DatePicker(L("Run at"), selection: $draft.runAt, in: Date()..., displayedComponents: [.date, .hourAndMinute])
        case .interval:
            Stepper(L("Every \(describeInterval(draft.intervalSeconds)) (\(draft.intervalSeconds) s)"), value: $draft.intervalSeconds, in: 1...31_536_000, step: 60)
            Text(L("Fixed cadence measured from each run's slot; missed slots are skipped, not replayed."))
                .font(.caption).foregroundStyle(.secondary)
        case .cron:
            TextField(L("Cron (minute hour day-of-month month day-of-week)"), text: $draft.cron)
            TextField(L("Time zone (IANA, e.g. Asia/Seoul)"), text: $draft.timezone)
            Text(L("Example: “0 7 * * 1-5” runs at 07:00 on weekdays."))
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func save() {
        error = nil
        do {
            if let taskID = editingTaskID {
                let update = try draft.update(taskID: taskID)
                saving = true
                Task {
                    let saved = await state.updateScheduledTask(update)
                    if saved != nil {
                        onSaved()
                        dismiss()
                    } else {
                        error = state.lastError ?? L("Could not save the task.")
                    }
                    saving = false
                }
            } else {
                let spec = try draft.spec()
                saving = true
                Task {
                    let saved = await state.createScheduledTask(spec)
                    if saved == nil {
                        error = state.lastError ?? L("Could not create the task.")
                    } else {
                        onSaved()
                        dismiss()
                    }
                    saving = false
                }
            }
        } catch let draftError as DraftError {
            error = draftError.message
        } catch {
            self.error = String(describing: error)
        }
    }
}

// MARK: - Run history sheet

private struct TaskRunsSheet: View {
    let state: AppState
    let task: ScheduledTask
    @Environment(\.dismiss) private var dismiss
    @State private var runs: [TaskRun] = []
    @State private var loading = true

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(L("Run history")).font(.title3.bold())
                    Text(task.spec.name).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button(L("Refresh")) { Task { await load() } }
                Button(L("Close")) { dismiss() }
            }
            .padding(16)
            Divider()
            if loading {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if runs.isEmpty {
                Text(L("This task has not run yet.")).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(runs) { run in
                    VStack(alignment: .leading, spacing: 3) {
                        HStack {
                            Text(stateText(run.status.rawValue).capitalized).font(.callout.bold())
                                .foregroundStyle(color(for: run.status))
                            Spacer()
                            Text(L("Attempt \(run.attempt)")).font(.caption).foregroundStyle(.secondary)
                        }
                        Text(L("Slot \(run.scheduledFor.shown(date: .abbreviated, time: .standard)) · started \(run.startedAt.shown(date: .omitted, time: .standard))"))
                            .font(.caption).foregroundStyle(.secondary)
                        if let finished = run.finishedAt {
                            let seconds = max(0, finished.timeIntervalSince(run.startedAt))
                            Text(L("Finished in \(String(format: "%.1f", seconds)) s")).font(.caption).foregroundStyle(.secondary)
                        }
                        if let error = run.error {
                            Text(coreText(error)).font(.caption).foregroundStyle(.red)
                        }
                        let summary = describeResult(run.result)
                        if summary != "—" {
                            Text(summary).font(.caption).textSelection(.enabled)
                        }
                    }
                    .padding(.vertical, 2)
                }
            }
        }
        .frame(width: 520, height: 480)
        .task { await load() }
    }

    private func color(for status: TaskRunStatus) -> Color {
        switch status {
        case .succeeded: return .green
        case .failed, .interrupted: return .red
        case .running: return .blue
        case .skipped: return .orange
        case .cancelled: return .secondary
        }
    }

    private func load() async {
        loading = true
        runs = await state.fetchSchedulerRuns(taskID: task.id, limit: 100)
        loading = false
    }
}

// MARK: - Automation tab

struct AutomationTab: View {
    @Bindable var state: AppState

    var body: some View {
        Form {
            Section {
                if let status = state.automationStatus {
                    LabeledContent(L("Helper"), value: helperText(status))
                    LabeledContent(L("Allowed actions"), value: "\(status.adapterCount)")
                    LabeledContent(L("User activity"), value: activityText(status))
                    if status.pausedForUser {
                        Label(L("Paused: you are using the keyboard or mouse"), systemImage: "pause.circle")
                            .foregroundStyle(.orange)
                    }
                    if let error = status.lastError {
                        Text(coreText(error)).font(.caption).foregroundStyle(.red)
                    }
                } else {
                    Text(L("Checking…")).foregroundStyle(.secondary)
                }
                Button(L("Refresh")) { Task { await state.refreshAutomation() } }
            } header: {
                Text(L("Computer control"))
            } footer: {
                Text(L("Automation waits until you have been idle for a moment before any action. While you type or move the mouse it pauses, and if you keep going the action is refused with USER_ACTIVE — nothing runs. It is also paused while the Mac sleeps."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                if let status = state.automationStatus {
                    permissionRow(
                        title: L("Accessibility (read idle time only)"),
                        granted: status.permissionState.accessibility,
                        target: "accessibility"
                    )
                    permissionRow(
                        title: L("Automation for Notes"),
                        granted: status.permissionState.automationTargets.contains("com.apple.Notes"),
                        target: "com.apple.Notes"
                    )
                    Text(L("Accessibility is only used to read how many seconds ago you last touched the keyboard or mouse. Nothing is typed, clicked, recorded, or sent to the model."))
                        .font(.caption).foregroundStyle(.secondary)
                }
            } header: {
                Text(L("macOS permissions"))
            }
            Section {
                if state.automationAdapters.isEmpty {
                    Text(L("Loading the allowlist…")).foregroundStyle(.secondary)
                }
                ForEach(state.automationAdapters) { adapter in
                    VStack(alignment: .leading, spacing: 2) {
                        Label(coreText(adapter.title), systemImage: icon(for: adapter.id))
                        Text(coreText(adapter.description)).font(.caption).foregroundStyle(.secondary)
                        Text(adapter.id.rawValue + (adapter.requiresPermission.map { " · " + L("needs \($0)") } ?? ""))
                            .font(.caption2.monospaced()).foregroundStyle(.secondary)
                    }
                }
                Text(L("There is no arbitrary script, shell or synthetic-input action. Agent tasks must get your approval before any action runs: open_app and create_note per app, and run_shortcut with a fresh confirmation every single time (a shortcut can do anything)."))
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Text(L("Allowlisted actions"))
            }
            Section {
                if let status = state.automationStatus {
                    if status.shortcuts.isEmpty {
                        Text(L("No shortcuts found")).foregroundStyle(.secondary)
                    } else {
                        ForEach(status.shortcuts) { shortcut in
                            Text(shortcut.name)
                        }
                    }
                    LabeledContent(L("Apps listed for open_app"), value: "\(status.apps.count)")
                }
            } header: {
                Text(L("Shortcuts and apps"))
            } footer: {
                Text(L("Shortcuts are listed read-only. A shortcut only runs after the agent asks you to confirm that exact run."))
                    .font(.caption).foregroundStyle(.secondary)
            }
            Section {
                Text(L("The idle pause before an action (user_pause_seconds, default 2 s) and how long it waits for you to stop (max_wait_for_idle_seconds, default 20 s) are set in the [automation] section of config.toml."))
                    .font(.caption).foregroundStyle(.secondary)
            } header: {
                Text(L("Config file"))
            }
        }
        .formStyle(.grouped)
        .task {
            await state.refreshAutomationAdapters()
            await state.refreshAutomation()
        }
    }

    private func helperText(_ status: AutomationStatus) -> String {
        if !status.available { return L("Not found") }
        return status.helperRunning ? L("Running") : L("Ready (starts on demand)")
    }

    private func activityText(_ status: AutomationStatus) -> String {
        guard let idle = status.idleSeconds else { return status.available ? L("Unknown") : "—" }
        let idleText = idle >= 60 ? L("\(Int(idle / 60)) min ago") : L("\(Int(idle)) s ago")
        return L("Last input \(idleText)") + " · " + (status.userActive ? L("active") : L("idle"))
    }

    private func icon(for action: AutomationActionId) -> String {
        switch action {
        case .openApp: return "app"
        case .createNote: return "note.text"
        case .runShortcut: return "bolt"
        }
    }

    private func permissionRow(title: String, granted: Bool, target: String) -> some View {
        HStack {
            Image(systemName: granted ? "checkmark.circle.fill" : "circle")
                .foregroundStyle(granted ? .green : .secondary)
            Text(title)
            Spacer()
            if granted {
                Text(L("Granted")).font(.caption).foregroundStyle(.secondary)
            } else {
                Button(L("Request")) {
                    Task { _ = await state.requestAutomationPermission(target) }
                }
            }
        }
    }
}
