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

    var body: some View {
        HSplitView {
            VStack(alignment: .leading, spacing: 0) {
                searchBar
                Divider()
                List(state.memoryHits, id: \.memory.uid, selection: $selection) { hit in
                    MemoryRow(memory: hit.memory, snippet: hit.snippet).tag(hit.memory.uid)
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
                    Text(state.memoryHits.isEmpty ? "Search your memories, or add one" : "Select a memory")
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
        .sheet(isPresented: $adding) { AddMemorySheet(state: state, isPresented: $adding) }
    }

    private var searchBar: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                TextField("Search memories", text: $query)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { Task { await search() } }
                    .accessibilityIdentifier("memory.query")
                Button { adding = true } label: { Image(systemName: "plus") }.help("Remember something")
            }
            HStack {
                Picker("Kind", selection: $kind) {
                    Text("All kinds").tag(MemoryKind?.none)
                    ForEach(MemoryKind.allCases, id: \.self) { Text($0.rawValue).tag(MemoryKind?.some($0)) }
                }
                .labelsHidden()
                .fixedSize()
                Toggle("Inactive", isOn: $showInactive).toggleStyle(.checkbox)
                    .help("Also show candidates, disputed, superseded and retracted memories")
                Toggle("Sensitive", isOn: $includeSensitive).toggleStyle(.checkbox)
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
                    Text("\(stats.sessions) chats · \(stats.messages) messages").font(.caption2).foregroundStyle(.secondary)
                }
                Spacer()
                Toggle("Include sensitive", isOn: $exportSensitive).toggleStyle(.checkbox).font(.caption2)
                Button("Export…") {
                    Task { await state.exportMemories(includeArchive: true, includeSensitive: exportSensitive) }
                }
                .font(.caption)
            }
            if let export = state.lastExport {
                HStack {
                    Text("Exported \(export.memories) memories, \(export.events) events").font(.caption2)
                    Spacer()
                    Button("Show in Finder") {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: export.directory)])
                    }
                    .buttonStyle(.borderless).font(.caption2)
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
                Text(memory.kind.rawValue)
                Text(memory.status.rawValue).foregroundStyle(memory.status == .active ? Color.secondary : .orange)
                Text(VerificationLabel.text(memory.verification))
                if memory.sensitivity == .sensitive { Image(systemName: "lock.fill").help("Sensitive") }
            }
            .font(.caption2)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 2)
    }
}

enum VerificationLabel {
    static func text(_ verification: Verification) -> String {
        switch verification {
        case .userStated: "you said it"
        case .userConfirmed: "you confirmed it"
        case .toolObserved: "observed by a tool"
        case .modelInferred: "model's guess"
        case .untrustedSource: "untrusted source"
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
                    TextField("Content", text: $content, axis: .vertical).lineLimit(2...6).textFieldStyle(.roundedBorder)
                    TextField("Value (object)", text: $object).textFieldStyle(.roundedBorder)
                    Slider(value: $importance, in: 0...1) { Text("Importance") }
                    HStack {
                        Spacer()
                        Button("Cancel") { editing = false }
                        Button("Save") { save() }.keyboardShortcut(.defaultAction)
                    }
                } else {
                    Text(memory.content).font(.title3).textSelection(.enabled)
                    Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 3) {
                        row("Kind", memory.kind.rawValue)
                        row("Status", memory.status.rawValue)
                        row("Where from", VerificationLabel.text(memory.verification))
                        row("Confidence", String(format: "%.2f", memory.confidence))
                        row("Importance", String(format: "%.2f", memory.importance))
                        row("Sensitivity", memory.sensitivity.rawValue)
                        row("Version", "\(memory.version)")
                        if let predicate = memory.predicate { row("Fact", "\(memory.subject) · \(predicate) · \(memory.object ?? "")") }
                        row("Updated", memory.updatedAt.formatted(date: .abbreviated, time: .shortened))
                    }
                    .font(.caption)
                    actions
                }
                if !memory.sources.isEmpty {
                    GroupBox("Sources") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(Array(memory.sources.enumerated()), id: \.offset) { _, source in
                                VStack(alignment: .leading, spacing: 1) {
                                    Text("“\(source.excerpt)”").font(.caption).textSelection(.enabled)
                                    Text("\(source.trust.rawValue) · \(source.addedBy)").font(.caption2).foregroundStyle(.secondary)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                if detail.versions.count > 1 {
                    GroupBox("History") {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(detail.versions.reversed(), id: \.version) { version in
                                VStack(alignment: .leading, spacing: 1) {
                                    Text("v\(version.version) · \(version.status.rawValue) · \(version.changeReason)")
                                        .font(.caption2).foregroundStyle(.secondary)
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
            Button("Edit") {
                content = memory.content
                object = memory.object ?? ""
                importance = memory.importance
                editing = true
            }
            .disabled(memory.status == .retracted || memory.status == .superseded)
            if memory.verification != .userStated && memory.verification != .userConfirmed {
                Button("Confirm it's true") { Task { await state.verifyMemory(memory.uid) } }
                    .help("Marks it as confirmed by you")
            }
            Spacer()
            Button("Delete…", role: .destructive) { confirmDelete = true }
        }
        if memory.status != .retracted {
            HStack {
                TextField("Why is it wrong? (optional)", text: $retractReason).textFieldStyle(.roundedBorder).font(.caption)
                Button("Retract") { Task { await state.retractMemory(memory.uid, reason: retractReason) } }
                    .help("Keeps it in history but stops using it")
            }
        }
        Color.clear.frame(height: 0)
            .confirmationDialog("Delete this memory permanently?", isPresented: $confirmDelete) {
                Button("Delete permanently", role: .destructive) {
                    Task { await state.deleteMemory(target: .memory, id: memory.uid.uuidString, reason: "deleted by the user") }
                }
            } message: {
                Text("It is erased with its history. This cannot be undone.")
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
            Text("Remember something").font(.headline)
            TextField("e.g. I prefer short answers in Korean", text: $content, axis: .vertical)
                .lineLimit(2...5)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("memory.new")
            Picker("Kind", selection: $kind) {
                Text("Fact").tag(MemoryKind.semantic)
                Text("Event").tag(MemoryKind.episodic)
                Text("Standing preference").tag(MemoryKind.procedural)
                Text("Relationship").tag(MemoryKind.relational)
            }
            Slider(value: $importance, in: 0...1) { Text("Importance") }
            if let result { Text(result).font(.caption).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Cancel") { isPresented = false }
                Button("Remember") {
                    let text = content
                    Task {
                        let written = await state.remember(content: text, kind: kind, importance: importance)
                        if let written, written.outcome != .rejected {
                            isPresented = false
                        } else {
                            result = written?.reason ?? state.lastError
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
