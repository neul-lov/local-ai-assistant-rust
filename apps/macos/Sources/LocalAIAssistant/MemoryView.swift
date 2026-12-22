import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Long-term memory browser: search, read versions and sources, add, edit, verify, retract,
/// delete and export. Every change is made by the core (and versioned); this view only asks.
struct MemoryView: View {
    @Bindable var state: AppState
    @State private var query = ""
    @State private var kind: MemoryKind?
    @State private var showInactive = false
    @State private var includeSensitive = false
    @State private var selection: UUID?
    @State private var adding = false
    @State private var exportSensitive = false
    @State private var deleting: MemoryRecord?
    @State private var confirmDeleteAll = false
    @State private var deletingAll = false

    var body: some View {
        HSplitView {
            VStack(alignment: .leading, spacing: 0) {
                searchBar
                Divider()
                List(state.memoryHits, id: \.memory.uid, selection: $selection) { hit in
                    HStack {
                        MemoryRow(memory: hit.memory, snippet: hit.snippet)
                        Spacer(minLength: 4)
                        Button { deleting = hit.memory } label: { Image(systemName: "trash") }
                            .buttonStyle(.borderless)
                            .help(L("Delete…")).accessibilityLabel(L("Delete…"))
                            .accessibilityIdentifier("memory.delete")
                    }
                    .tag(hit.memory.uid)
                }
                .accessibilityIdentifier("memory.list")
                Divider()
                footer
            }
            .frame(minWidth: 300, idealWidth: 340)
            Group {
                if let detail = state.memoryDetail, detail.memory.uid == selection {
                    MemoryDetailView(state: state, detail: detail)
                } else {
                    Text(state.memoryHits.isEmpty ? L("Search your memories, or add one") : L("Select a memory"))
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 360)
        }
        .frame(minWidth: 700, minHeight: 500)
        .onAppear { Task { await search() } }
        .onChange(of: selection) { _, uid in
            if let uid { Task { await state.loadMemory(uid) } }
        }
        .confirmationDialog(L("Delete this memory permanently?"),
                            isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }), presenting: deleting) { memory in
            Button(L("Delete permanently"), role: .destructive) {
                Task { await state.deleteMemory(target: .memory, id: memory.uid.uuidString, reason: "deleted by the user") }
            }
        } message: { memory in
            Text(verbatim: "“\(memory.content.prefix(120))”\n" + L("It is erased with its history. This cannot be undone."))
        }
        .sheet(isPresented: $adding) { AddMemorySheet(state: state, isPresented: $adding) }
    }

    private var searchBar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                TextField(L("Search memories"), text: $query)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { Task { await search() } }
                    .accessibilityIdentifier("memory.query")
                Button { adding = true } label: { Image(systemName: "plus") }.help(L("Remember something"))
            }
            HStack {
                Picker(L("Kind"), selection: $kind) {
                    Text(L("All kinds")).tag(MemoryKind?.none)
                    ForEach(MemoryKind.allCases, id: \.self) { Text(stateText($0.rawValue)).tag(MemoryKind?.some($0)) }
                }
                .labelsHidden()
                .fixedSize()
                Toggle(L("Inactive"), isOn: $showInactive).toggleStyle(.checkbox)
                    .help(L("Also show candidates, disputed, superseded and retracted memories"))
                Toggle(L("Sensitive"), isOn: $includeSensitive).toggleStyle(.checkbox)
            }
            .font(.caption)
            .onChange(of: kind) { Task { await search() } }
            .onChange(of: showInactive) { Task { await search() } }
            .onChange(of: includeSensitive) { Task { await search() } }
            if let error = state.lastError {
                ErrorBanner(message: error) { state.clearError() }
            }
        }
        .padding(10)
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                if let stats = state.memoryStats {
                    Text(L("\(stats.sessions) chats · \(stats.messages) messages")).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Toggle(L("Include sensitive"), isOn: $exportSensitive).toggleStyle(.checkbox).font(.caption)
                Button(L("Export…")) {
                    Task { await state.exportMemories(includeArchive: true, includeSensitive: exportSensitive) }
                }
                .font(.caption)
            }
            HStack {
                Button(L("Delete all memories…"), role: .destructive) { confirmDeleteAll = true }
                    .buttonStyle(.borderless).foregroundStyle(.red).font(.caption)
                    .disabled(deletingAll)
                    .accessibilityIdentifier("memory.deleteAll")
                if deletingAll { ProgressView().controlSize(.small) }
            }
            .confirmationDialog(L("Delete all long-term memories?"), isPresented: $confirmDeleteAll) {
                Button(L("Delete permanently"), role: .destructive) {
                    deletingAll = true
                    Task {
                        await state.deleteAllMemories()
                        await search()
                        deletingAll = false
                    }
                }
            } message: {
                Text(L("Conversations stay, and what is still said in them may be remembered again later. This cannot be undone."))
            }
            if let export = state.lastExport {
                HStack {
                    Text(L("Exported \(export.memories) memories, \(export.events) events")).font(.caption)
                    Spacer()
                    Button(L("Show in Finder")) {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: export.directory)])
                    }
                    .buttonStyle(.borderless).font(.caption)
                }
            }
        }
        .padding(8)
    }

    private func search() async {
        let statuses: [MemoryStatus] = showInactive ? MemoryStatus.allCases : [.active]
        await state.searchMemories(query, kinds: kind.map { [$0] }, statuses: statuses,
                                   includeSensitive: includeSensitive, limit: 100)
    }
}

struct MemoryRow: View {
    let memory: MemoryRecord
    let snippet: String

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(memory.content).lineLimit(2)
            HStack(spacing: 6) {
                Text(stateText(memory.kind.rawValue))
                Text(stateText(memory.status.rawValue)).foregroundStyle(memory.status == .active ? Color.secondary : .orange)
                Text(VerificationLabel.text(memory.verification))
                if memory.sensitivity == .sensitive { Image(systemName: "lock.fill").help(L("Sensitive")) }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 2)
    }
}

enum VerificationLabel {
    static func text(_ verification: Verification) -> String {
        switch verification {
        case .userStated: L("you said it")
        case .userConfirmed: L("you confirmed it")
        case .toolObserved: L("observed by a tool")
        case .modelInferred: L("model's guess")
        case .untrustedSource: L("untrusted source")
        }
    }
}

struct MemoryDetailView: View {
    @Bindable var state: AppState
    let detail: MemoryDetail
    @State private var editing = false
    @State private var content = ""
    @State private var object = ""
    @State private var importance = 0.5
    @State private var retractReason = ""
    @State private var confirmDelete = false

    private var memory: MemoryRecord { detail.memory }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                if editing {
                    TextField(L("Content"), text: $content, axis: .vertical).lineLimit(2...6).textFieldStyle(.roundedBorder)
                    TextField(L("Value (object)"), text: $object).textFieldStyle(.roundedBorder)
                    Slider(value: $importance, in: 0...1) { Text(L("Importance")) }
                    HStack {
                        Spacer()
                        Button(L("Cancel")) { editing = false }
                        Button(L("Save")) { save() }.keyboardShortcut(.defaultAction)
                    }
                } else {
                    Text(memory.content).font(.title3).textSelection(.enabled)
                    Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 3) {
                        row(L("Kind"), stateText(stateText(memory.kind.rawValue)))
                        row(L("Status"), stateText(stateText(memory.status.rawValue)))
                        row(L("Where from"), VerificationLabel.text(memory.verification))
                        row(L("Confidence"), String(format: "%.2f", memory.confidence))
                        row(L("Importance"), String(format: "%.2f", memory.importance))
                        row(L("Sensitivity"), stateText(stateText(memory.sensitivity.rawValue)))
                        row(L("Version"), "\(memory.version)")
                        if let predicate = memory.predicate { row(L("Fact"), "\(memory.subject) · \(predicate) · \(memory.object ?? "")") }
                        row(L("Updated"), memory.updatedAt.shown(date: .abbreviated, time: .shortened))
                    }
                    .font(.caption)
                    actions
                }
                if !memory.sources.isEmpty {
                    GroupBox(L("Sources")) {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(Array(memory.sources.enumerated()), id: \.offset) { _, source in
                                VStack(alignment: .leading, spacing: 1) {
                                    Text("“\(source.excerpt)”").font(.caption).textSelection(.enabled)
                                    Text("\(stateText(source.trust.rawValue)) · \(source.addedBy)").font(.caption).foregroundStyle(.secondary)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                if detail.versions.count > 1 {
                    GroupBox(L("History")) {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(detail.versions.reversed(), id: \.version) { version in
                                VStack(alignment: .leading, spacing: 1) {
                                    Text("v\(version.version) · \(stateText(version.status.rawValue)) · \(version.changeReason)")
                                        .font(.caption).foregroundStyle(.secondary)
                                    Text(version.content).font(.caption)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
            }
            .padding(12)
        }
        .onChange(of: memory.uid) { editing = false }
    }

    @ViewBuilder private var actions: some View {
        HStack {
            Button(L("Edit")) {
                content = memory.content
                object = memory.object ?? ""
                importance = memory.importance
                editing = true
            }
            .disabled(memory.status == .retracted || memory.status == .superseded)
            if memory.verification != .userStated && memory.verification != .userConfirmed {
                Button(L("Confirm it's true")) { Task { await state.verifyMemory(memory.uid) } }
                    .help(L("Marks it as confirmed by you"))
            }
            Spacer()
            Button(L("Delete…"), role: .destructive) { confirmDelete = true }
        }
        if memory.status != .retracted {
            HStack {
                TextField(L("Why is it wrong? (optional)"), text: $retractReason).textFieldStyle(.roundedBorder).font(.caption)
                Button(L("Retract")) { Task { await state.retractMemory(memory.uid, reason: retractReason) } }
                    .help(L("Keeps it in history but stops using it"))
            }
        }
        Color.clear.frame(height: 0)
            .confirmationDialog(L("Delete this memory permanently?"), isPresented: $confirmDelete) {
                Button(L("Delete permanently"), role: .destructive) {
                    Task { await state.deleteMemory(target: .memory, id: memory.uid.uuidString, reason: "deleted by the user") }
                }
            } message: {
                Text(L("It is erased with its history. This cannot be undone."))
            }
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary)
            Text(value).textSelection(.enabled)
        }
    }

    private func save() {
        let uid = memory.uid
        let newContent = content == memory.content ? nil : content
        let newObject = object == (memory.object ?? "") ? nil : object
        let newImportance = abs(importance - memory.importance) < 0.001 ? nil : importance
        editing = false
        Task { await state.updateMemory(uid, content: newContent, object: newObject, importance: newImportance) }
    }
}

struct AddMemorySheet: View {
    @Bindable var state: AppState
    @Binding var isPresented: Bool
    @State private var content = ""
    @State private var kind: MemoryKind = .semantic
    @State private var importance = 0.5
    @State private var result: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(L("Remember something")).font(.headline)
            TextField(L("e.g. I prefer short answers in Korean"), text: $content, axis: .vertical)
                .lineLimit(2...5)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("memory.new")
            Picker(L("Kind"), selection: $kind) {
                Text(L("Fact")).tag(MemoryKind.semantic)
                Text(L("Event")).tag(MemoryKind.episodic)
                Text(L("Standing preference")).tag(MemoryKind.procedural)
                Text(L("Relationship")).tag(MemoryKind.relational)
            }
            Slider(value: $importance, in: 0...1) { Text(L("Importance")) }
            if let result { Text(result).font(.caption).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button(L("Cancel")) { isPresented = false }
                Button(L("Remember")) {
                    let text = content
                    Task {
                        let written = await state.remember(content: text, kind: kind, importance: importance)
                        if let written, written.outcome != .rejected {
                            isPresented = false
                        } else {
                            result = (written?.reason).map { coreText($0) } ?? state.lastError
                        }
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(16)
        .frame(width: 420)
    }
}
