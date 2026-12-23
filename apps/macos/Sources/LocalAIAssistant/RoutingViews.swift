import AppKit
import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Under the chat's header: which model answers, and whether this chat stays on this Mac.
struct RouteBar: View {
    @Bindable var state: AppState

    var body: some View {
        HStack(spacing: 8) {
            if let route = state.routing?.route {
                RouteLabel(route: route, active: state.routing?.active == true)
            } else {
                Label(waiting, systemImage: "arrow.triangle.branch").foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            lock
        }
        .font(.caption)
        .lineLimit(1)
        .padding(.horizontal, 12)
        .padding(.bottom, 6)
    }

    private var waiting: String {
        if state.routingMode == .localOnly { return L("Only models on this Mac") }
        return state.cloudUsable ? L("Cloud first") : L("No cloud model set up: models on this Mac answer")
    }

    @ViewBuilder private var lock: some View {
        let local = state.chatIsLocalOnly
        if state.routingMode != .localOnly {
            Button { Task { await state.keepChatLocal() } } label: {
                Label(local ? L("Stays on this Mac") : L("Keep on this Mac"), systemImage: local ? "lock.fill" : "lock.open")
            }
            .buttonStyle(.borderless)
            .disabled(!state.phase.isConnected || (local && !state.canUndoLocalOnly))
            .help(local
                  ? L("This chat never goes to a cloud model. Start a new chat to use the cloud again.")
                  : L("From now on this chat never goes to a cloud model. This cannot be taken back."))
            .accessibilityIdentifier("chat.localOnly")
        }
    }
}

/// Cloud, small local or large local model, with the reason when the cloud did not answer.
struct RouteLabel: View {
    let route: RouteTaken
    var active = false

    var body: some View {
        Label {
            Text(Self.text(route))
        } icon: {
            Image(systemName: route.tier.symbol).foregroundStyle(active ? Color.blue : Color.secondary)
        }
        .foregroundStyle(route.fellBack ? Color.orange : Color.secondary)
        .help(Self.detail(route))
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Self.detail(route))
        .accessibilityIdentifier("chat.route")
    }

    static func text(_ route: RouteTaken) -> String {
        if route.tier == .tinyLocal, route.modelID.isEmpty { return L("Quick reply") }
        guard route.tier == .cloudFree, !route.modelID.isEmpty else { return route.tier.label }
        return route.tier.label + " · " + route.modelID
    }

    static func detail(_ route: RouteTaken) -> String {
        if route.fellBack, let failure = CloudFailure(rawValue: route.reason) {
            return L("Answered on this Mac: \(failure.label)")
        }
        return route.modelID.isEmpty ? text(route) : L("Answered by \(route.modelID)")
    }
}

/// Settings › Model: where answers come from, the cloud model and the models on this Mac.
struct RoutingSettings: View {
    @Bindable var state: AppState
    @State private var key = ""

    var body: some View {
        Section(L("Where answers come from")) {
            SettingChoice(state: state, key: "routing.mode", title: L("Mode"), options: [
                (RoutingMode.hybrid.rawValue, L("Cloud, and a small local model for small talk")),
                (RoutingMode.cloudFirst.rawValue, L("Cloud first")),
                (RoutingMode.localOnly.rawValue, L("Only models on this Mac")),
            ])
            Label(L("Anything about your screen, accounts, passwords, mail, calendar, contacts, health or money is answered on this Mac in every mode, and so is the rest of that chat."),
                  systemImage: "lock")
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if let status = state.routing {
                LabeledContent(L("Last answer")) {
                    if let route = status.route { RouteLabel(route: route, active: status.active) } else { Text(L("None")) }
                }
                LabeledContent(L("Cloud model"), value: cloudState(status.cloud))
                LabeledContent(L("Small local model"), value: slotState(status.router))
                LabeledContent(L("Large local model"), value: slotState(status.worker))
            }
        }
        if state.routingMode != .localOnly { cloud }
        Section(L("Local models")) {
            SettingChoice(state: state, key: "routing.router_model_id", title: L("Small model (sorts requests, names chats)"),
                          options: options(small: true))
            SettingInt(state: state, key: "routing.router_idle_minutes", title: L("Free the small model after"), range: 1...240, unit: L(" min"))
            SettingChoice(state: state, key: "routing.worker_model_id", title: L("Large model"),
                          options: options(small: false))
            SettingInt(state: state, key: "routing.worker_idle_seconds", title: L("Free the large model after its answer"), range: 0...600, step: 10, unit: L(" s"))
            SettingInt(state: state, key: "routing.loaded_idle_minutes", title: L("Free a model you loaded yourself after"), range: 0...1440, step: 5, unit: L(" min"))
            SettingToggle(state: state, key: "routing.auto_titles", title: L("Name chats automatically"))
        }
    }

    private func changed() {
        key = "" // typed for the other provider
        Task { await state.refreshRouting() }
    }

    private var cloud: some View {
        Section(L("Cloud model")) {
            SettingChoice(state: state, key: "routing.cloud_provider", title: L("Provider"),
                          options: CloudProvider.allCases.map { ($0.rawValue, $0.label) })
            if state.cloudProvider == .custom {
                RoutingTextField(state: state, key: "routing.cloud_base_url", title: L("Address (e.g. https://example.com/v1)"))
            }
            RoutingTextField(state: state, key: "routing.cloud_model", title: L("Model name (empty: the suggested free model)"))
            keyRow
            SettingInt(state: state, key: "routing.cloud_timeout_seconds", title: L("Wait for the cloud at most"), range: 5...120, step: 5, unit: L(" s"))
            Label(L("What you write in a chat that is not private leaves this Mac and goes to this provider. On free plans it may be used to improve the provider's products."),
                  systemImage: "network")
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var keyRow: some View {
        let saved = state.routing?.cloud.keySaved == true
        let typed = key.trimmingCharacters(in: .whitespacesAndNewlines)
        return VStack(alignment: .leading, spacing: 4) {
            HStack {
                SecureField(L("API key"), text: $key)
                    .textContentType(.password)
                    .accessibilityIdentifier("routing.cloudKey")
                Button(L("Save")) {
                    Task { if await state.setCloudKey(typed) { key = "" } }
                }
                .disabled(typed.isEmpty)
                if saved {
                    Button(L("Remove"), role: .destructive) { Task { await state.setCloudKey(nil) } }
                }
                if let page = state.cloudProvider.keyPage {
                    Button(L("Get a key…")) { NSWorkspace.shared.open(page) }
                }
            }
            Text(saved ? L("A key is saved in your Keychain.") : L("Kept only in your Keychain, never shown again."))
                .font(.caption).foregroundStyle(.secondary)
        }
        .onChange(of: state.setting("routing.cloud_provider")) { before, _ in
            // A model's name means nothing to another provider.
            if before != nil { Task { await state.updateSettings(["routing.cloud_model": .string("")]) } }
            changed()
        }
        .onChange(of: state.setting("routing.cloud_base_url")) { changed() }
    }

    private func options(small: Bool) -> [(value: String, label: String)] {
        let fitting = state.models.filter { $0.available && (!small || $0.sizeBytes <= 1_200_000_000) }
        let none = small ? L("None") : L("The startup model")
        return [("", none)] + fitting.map { ($0.id, "\($0.displayName) · \(Bytes.format($0.sizeBytes))") }
    }

    private func cloudState(_ cloud: CloudStatus) -> String {
        switch cloud.state {
        case .ready: cloud.modelID
        case .off: L("off")
        case .notConfigured: cloud.keySaved || state.cloudProvider == .custom ? L("not set up") : L("needs an API key")
        case .coolingDown: cloud.lastFailure?.label ?? L("not reachable now")
        }
    }

    private func slotState(_ slot: ModelStatus) -> String {
        guard let model = slot.model else { return L("not in memory") }
        return "\(model.displayName) · \(stateText(slot.state.rawValue))"
    }
}

/// A text setting saved with Return.
private struct RoutingTextField: View {
    let state: AppState
    let key: String
    let title: String
    @State private var draft: String?

    var body: some View {
        TextField(title, text: Binding(
            get: { draft ?? state.setting(key)?.stringValue ?? "" },
            set: { draft = $0 }
        ))
        .onSubmit {
            guard let value = draft else { return }
            Task {
                if await state.updateSettings([key: .string(value.trimmingCharacters(in: .whitespacesAndNewlines))]) { draft = nil }
                await state.refreshRouting()
            }
        }
    }
}
