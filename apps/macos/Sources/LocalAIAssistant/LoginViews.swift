import LAIAssistantKit
import LAICoreClient
import SwiftUI

/// Settings › Accounts › Website sign-ins: accounts the user signs in to in a Chromium window.
struct WebsiteLoginsSection: View {
    @Bindable var state: AppState
    @State private var editor: LoginEditorMode?

    var body: some View {
        Section {
            let list = state.logins
            if list?.available == false {
                Label(L("No Chromium that can show a window was found. Install Google Chrome or Chromium, then restart the core."),
                      systemImage: "exclamationmark.triangle")
                    .font(.callout).foregroundStyle(.orange)
            }
            ForEach(list?.logins ?? []) { login in
                if let window = list?.window, window.loginID == login.id {
                    LoginWindowRow(state: state, login: login, window: window)
                } else {
                    LoginRow(state: state, login: login, busy: list?.window != nil, available: list?.available == true) {
                        editor = .edit(login)
                    }
                }
            }
            if list?.logins.isEmpty ?? true {
                Text(L("No website added yet.")).foregroundStyle(.secondary)
            }
            Menu(L("Add a website…")) {
                ForEach(LoginPreset.all) { preset in
                    Button(preset.name) { editor = .create(preset) }
                }
                Divider()
                Button(L("Another website…")) { editor = .create(LoginPreset(name: "", url: "https://")) }
            }
            .fixedSize()
            .accessibilityIdentifier("logins.add")
        } header: {
            Text(L("Website sign-ins (Chromium)"))
        } footer: {
            Text(L("You sign in yourself in a Chromium window. The password and the session are encrypted in the macOS Keychain. The password is used only to fill in that site's sign-in page, and the AI never sees it. An agent task can open the site signed in only after you approve it."))
                .font(.caption).foregroundStyle(.secondary)
        }
        .task {
            // The window's progress changes on its own (and the user may just close it).
            while !Task.isCancelled {
                await state.refreshLogins()
                try? await Task.sleep(for: .seconds(state.logins?.window == nil ? 10 : 1))
            }
        }
        .sheet(item: $editor) { LoginEditorSheet(state: state, mode: $0) }
    }
}

enum LoginEditorMode: Identifiable {
    case create(LoginPreset)
    case edit(SiteLogin)
    var id: String {
        switch self {
        case .create(let preset): "new-" + preset.id
        case .edit(let login): login.id.uuidString
        }
    }
}

private struct LoginRow: View {
    let state: AppState
    let login: SiteLogin
    let busy: Bool
    let available: Bool
    let edit: () -> Void
    @State private var confirmDelete = false

    var body: some View {
        HStack(alignment: .top) {
            VStack(alignment: .leading, spacing: 2) {
                Text(login.name)
                Text([login.origin, login.username].filter { !$0.isEmpty }.joined(separator: " · "))
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                if let at = login.signedInAt {
                    Label(L("Signed in \(at.shown(date: .abbreviated))"), systemImage: "checkmark.circle.fill")
                        .font(.caption).foregroundStyle(.green)
                } else {
                    Text(login.hasPassword ? L("Not signed in · password saved") : L("Not signed in"))
                        .font(.caption).foregroundStyle(.secondary)
                }
                if !login.agentAccess {
                    Text(L("Agent tasks may not use it")).font(.caption).foregroundStyle(.secondary)
                }
            }
            Spacer()
            Button(login.signedInAt == nil ? L("Sign in…") : L("Sign in again…")) { Task { await state.signIn(login.id) } }
                .disabled(busy || !available)
            Menu {
                Button(L("Edit"), action: edit)
                if login.signedInAt != nil {
                    Button(L("Sign out")) { Task { await state.signOut(login.id) } }
                }
                Divider()
                Button(L("Delete…"), role: .destructive) { confirmDelete = true }
            } label: { Image(systemName: "ellipsis.circle") }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .accessibilityLabel(L("More for \(login.name)"))
        }
        .confirmationDialog(L("Delete \(login.name)?"), isPresented: $confirmDelete) {
            Button(L("Delete"), role: .destructive) { Task { await state.deleteLogin(login.id) } }
        } message: {
            Text(L("Its password and session are removed from the Keychain. The account on the website is not changed."))
        }
    }
}

/// The sign-in box a chat opens (`connect_account`), in its own window: the menu bar popover closes
/// as soon as the Chromium window comes to the front.
struct ConnectAccountView: View {
    let state: AppState
    let request: AccountRequest
    let close: () -> Void
    @State private var name: String
    @State private var url: String
    @State private var username: String
    @State private var password = ""
    @State private var signingIn: UUID?
    @State private var startedAt = Date.distantFuture
    @State private var busy = false
    @State private var problem: String?

    init(state: AppState, request: AccountRequest, close: @escaping () -> Void) {
        self.state = state
        self.request = request
        self.close = close
        let saved = request.existing(in: state.logins?.logins ?? [])
        _name = State(initialValue: saved?.name ?? request.preset?.name ?? request.site)
        _url = State(initialValue: saved?.loginURL ?? request.preset?.url ?? "https://")
        _username = State(initialValue: saved?.username ?? "")
    }

    private var existing: SiteLogin? { request.existing(in: state.logins?.logins ?? []) }
    private var active: SiteLogin? { state.logins?.logins.first { $0.id == signingIn } }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let login = active, let window = state.logins?.window, window.loginID == login.id {
                LoginWindowRow(state: state, login: login, window: window)
            } else if let login = active, let at = login.signedInAt, at >= startedAt {
                Label(L("\(login.name) is connected"), systemImage: "checkmark.circle.fill")
                    .font(.headline).foregroundStyle(.green)
                Text(L("Agent tasks can now ask to open it signed in. Each task needs your approval."))
                    .font(.callout).foregroundStyle(.secondary)
                HStack { Spacer(); Button(L("Close"), action: close).keyboardShortcut(.defaultAction) }
            } else {
                form
            }
            if let error = problem ?? (signingIn == nil ? nil : state.lastError) {
                Text(error).font(.caption).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(20)
        .frame(width: 440)
        .task {
            await state.refreshLogins()
            if let existing, username.isEmpty, password.isEmpty { // not over something already typed
                (name, url, username) = (existing.name, existing.loginURL, existing.username)
            }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard signingIn != nil, !busy else { continue }
                await state.refreshLogins()
                if state.logins?.window == nil, (active?.signedInAt ?? .distantPast) < startedAt {
                    problem = state.lastError ?? L("The Chromium window was closed before the sign-in finished.")
                    signingIn = nil
                }
            }
        }
    }

    @ViewBuilder private var form: some View {
        Text(name.isEmpty ? L("Connect an account") : L("Connect \(name)")).font(.headline)
        if request.preset != nil || existing != nil {
            Label(URL(string: url)?.host() ?? url, systemImage: "lock.fill").font(.callout).foregroundStyle(.secondary)
        } else {
            TextField(L("Name"), text: $name)
            TextField(L("Sign-in address"), text: $url)
        }
        if existing?.signedInAt != nil {
            Text(L("Already signed in. Sign in again to replace the session.")).font(.caption).foregroundStyle(.secondary)
        }
        TextField(L("Email or user name"), text: $username)
            .accessibilityIdentifier("connect.username")
        SecureField(existing?.hasPassword == true && username == existing?.username
                    ? L("Password (saved; type to replace)") : L("Password (optional: you can type it in the window)"),
                    text: $password)
            .accessibilityIdentifier("connect.password")
        Text(L("Type them here, not in the chat. The password is encrypted in the macOS Keychain and the AI never sees it. It is used only to fill in the sign-in page at the address above."))
            .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        if url.contains("google.com") {
            Text(L("Google may refuse to sign in inside a browser an app controls. If it does, use “Link Google account” in Settings › Accounts for Gmail and Calendar."))
                .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        if state.logins?.available == false {
            Text(L("No Chromium that can show a window was found. Install Google Chrome or Chromium, then restart the core."))
                .font(.caption).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
        }
        HStack {
            if busy { ProgressView().controlSize(.small) }
            Spacer()
            Button(L("Cancel"), action: close).keyboardShortcut(.cancelAction)
            Button(L("Sign in"), action: submit).keyboardShortcut(.defaultAction)
                .disabled(busy || state.logins?.available != true || state.logins?.window != nil
                    || name.trimmingCharacters(in: .whitespaces).isEmpty)
                .accessibilityIdentifier("connect.signIn")
        }
    }

    private func submit() {
        busy = true
        problem = nil
        startedAt = Date()
        let payload = LoginsSavePayload(id: existing?.id, name: name.trimmingCharacters(in: .whitespaces), loginURL: url,
                                        username: username, password: password.isEmpty ? nil : password,
                                        agentAccess: existing?.agentAccess ?? true)
        Task {
            state.clearError()
            signingIn = await state.connectAccount(payload)
            if signingIn == nil { problem = state.lastError } else { password = "" }
            busy = false
        }
    }
}

/// The sign-in whose window is open now.
private struct LoginWindowRow: View {
    let state: AppState
    let login: SiteLogin
    let window: LoginWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                ProgressView().controlSize(.small)
                Text(L("Sign in to \(login.name) in the Chromium window")).bold()
            }
            Text(hint).font(.caption).foregroundStyle(.secondary)
            HStack {
                Button(L("I'm signed in")) { Task { await state.finishSignIn() } }
                    .buttonStyle(.borderedProminent)
                    .disabled(window.signInForm)
                    .accessibilityIdentifier("logins.finish")
                Button(L("Cancel")) { Task { await state.finishSignIn(cancel: true) } }
            }
        }
        .padding(.vertical, 2)
    }

    private var hint: String {
        if window.signInForm {
            return window.filledPassword
                ? L("The saved password was filled in. Press the site's sign-in button, and answer any verification yourself.")
                : L("Type what the site asks for in that window. It stays in the window.")
        }
        return L("When the site shows that you are signed in, press “I'm signed in”.")
    }
}

private struct LoginEditorSheet: View {
    let state: AppState
    let mode: LoginEditorMode
    @Environment(\.dismiss) private var dismiss
    @State private var name: String
    @State private var url: String
    @State private var username: String
    @State private var password = ""
    @State private var agentAccess: Bool
    @State private var saving = false

    init(state: AppState, mode: LoginEditorMode) {
        self.state = state
        self.mode = mode
        switch mode {
        case .create(let preset):
            _name = State(initialValue: preset.name)
            _url = State(initialValue: preset.url)
            _username = State(initialValue: "")
            _agentAccess = State(initialValue: true)
        case .edit(let login):
            _name = State(initialValue: login.name)
            _url = State(initialValue: login.loginURL)
            _username = State(initialValue: login.username)
            _agentAccess = State(initialValue: login.agentAccess)
        }
    }

    private var existing: SiteLogin? {
        if case .edit(let login) = mode { login } else { nil }
    }

    var body: some View {
        VStack(spacing: 0) {
            Form {
                Section(existing == nil ? L("Add a website sign-in") : L("Edit website sign-in")) {
                    TextField(L("Name"), text: $name)
                    TextField(L("Sign-in address"), text: $url)
                    TextField(L("Email or user name (optional)"), text: $username)
                    SecureField(existing?.hasPassword == true ? L("Password (saved; type to replace)") : L("Password (optional)"), text: $password)
                        .accessibilityIdentifier("logins.password")
                    Text(L("Stored encrypted in the macOS Keychain and never shown again, here or to the AI. Leave it empty to type it in the window each time."))
                        .font(.caption).foregroundStyle(.secondary)
                    Toggle(L("Agent tasks may ask to use this account"), isOn: $agentAccess)
                }
                if url.contains("google.com") {
                    Text(L("Google may refuse to sign in inside a browser an app controls. If it does, use “Link Google account” above for Gmail and Calendar."))
                        .font(.caption).foregroundStyle(.secondary)
                }
                if let error = state.lastError {
                    Text(error).font(.caption).foregroundStyle(.red)
                }
            }
            .formStyle(.grouped)
            HStack {
                Spacer()
                Button(L("Cancel")) { dismiss() }.keyboardShortcut(.cancelAction)
                Button(L("Save"), action: save).keyboardShortcut(.defaultAction)
                    .disabled(saving || name.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .padding(16)
        }
        .frame(width: 480, height: 420)
    }

    private func save() {
        saving = true
        let payload = LoginsSavePayload(id: existing?.id, name: name, loginURL: url, username: username,
                                        password: password.isEmpty ? nil : password, agentAccess: agentAccess)
        Task {
            state.clearError()
            if await state.saveLogin(payload) {
                password = ""
                dismiss()
            }
            saving = false
        }
    }
}

/// Low / Medium / High effort, next to the model.
struct EffortMenu: View {
    @Bindable var state: AppState

    var body: some View {
        Menu {
            Picker(L("Effort"), selection: Binding(
                get: { state.effort },
                set: { level in Task { await state.setEffort(level) } }
            )) {
                ForEach(EffortLevel.allCases, id: \.self) { level in
                    Label(level.label, systemImage: level.symbol).tag(level)
                }
            }
            .pickerStyle(.inline)
        } label: {
            Image(systemName: state.effort.symbol)
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .disabled(!state.phase.isConnected)
        .help(L("Effort: \(state.effort.label). Lower effort uses less GPU and CPU and answers more slowly"))
        .accessibilityLabel(L("Effort: \(state.effort.label)"))
        .accessibilityIdentifier("chat.effort")
    }
}
