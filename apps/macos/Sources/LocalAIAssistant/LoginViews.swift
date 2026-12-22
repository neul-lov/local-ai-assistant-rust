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
                    SignInProgressView(state: state, login: login, window: window)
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
            Text(L("With a saved user name and password the app signs in by itself in a hidden Chromium window and asks you only for a second step. Without them you sign in yourself in the window. The password and the session are encrypted in the macOS Keychain, and the AI never sees them. An agent task can open the site signed in only after you approve it."))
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

/// The sign-in box a chat opens (`connect_account`), at the end of that chat.
struct ConnectAccountView: View {
    let state: AppState
    let request: AccountRequest
    @State private var name: String
    @State private var url: String
    @State private var username: String
    @State private var password = ""
    @State private var busy = false
    @State private var problem: String?
    @FocusState private var focus: Field?
    private enum Field { case username, password }

    init(state: AppState, request: AccountRequest) {
        self.state = state
        self.request = request
        let saved = request.existing(in: state.logins?.logins ?? [])
        _name = State(initialValue: saved?.name ?? request.preset?.name ?? request.site)
        _url = State(initialValue: saved?.loginURL ?? request.preset?.url ?? "https://")
        _username = State(initialValue: saved?.username ?? "")
    }

    private var signingIn: UUID? { state.boxSignIn }
    private func close() { Task { await state.dismissSignInBox() } }
    private var existing: SiteLogin? { request.existing(in: state.logins?.logins ?? []) }
    private var active: SiteLogin? { state.logins?.logins.first { $0.id == signingIn } }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let login = active, let window = state.logins?.window, window.loginID == login.id {
                SignInProgressView(state: state, login: login, window: window)
            } else if let login = active, let at = login.signedInAt, at >= state.boxStartedAt {
                Label(L("\(login.name) is connected"), systemImage: "checkmark.circle.fill")
                    .font(.headline).foregroundStyle(.green)
                Text(L("Agent tasks can now ask to open it signed in. Each task needs your approval."))
                    .font(.callout).foregroundStyle(.secondary)
                HStack { Spacer(); Button(L("Close"), action: close) }
            } else {
                form
            }
            if let error = problem ?? (signingIn == nil ? nil : state.lastError) {
                Text(error).font(.caption).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
            }
        }
        .textFieldStyle(.roundedBorder)
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 12))
        .overlay(RoundedRectangle(cornerRadius: 12).stroke(Color.accentColor.opacity(0.5)))
        .accessibilityIdentifier("chat.signIn")
        .task {
            await state.refreshLogins()
            if let existing, username.isEmpty, password.isEmpty { // not over something already typed
                (name, url, username) = (existing.name, existing.loginURL, existing.username)
            }
            if signingIn == nil { focus = username.isEmpty ? .username : .password }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard signingIn != nil, !busy else { continue }
                await state.refreshLogins()
                if state.logins?.window == nil, (active?.signedInAt ?? .distantPast) < state.boxStartedAt {
                    problem = state.lastError // nil: the user went back
                    state.boxSignInEnded()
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
            .focused($focus, equals: .username)
            .onSubmit { focus = .password }
            .accessibilityIdentifier("connect.username")
        SecureField(existing?.hasPassword == true && username == existing?.username
                    ? L("Password (saved; type to replace)") : L("Password"),
                    text: $password)
            .focused($focus, equals: .password)
            .onSubmit { if canSubmit { submit() } }
            .accessibilityIdentifier("connect.password")
        Text(L("Type them in this box, not in the message field. The password is encrypted in the macOS Keychain and the AI never sees it. The app uses it only to sign in at the address above, in a hidden window."))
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
            Button(L("Cancel"), action: close)
            Button(L("Sign in"), action: submit).buttonStyle(.borderedProminent)
                .disabled(!canSubmit)
                .accessibilityIdentifier("connect.signIn")
        }
    }

    private var canSubmit: Bool {
        !busy && state.logins?.available == true && state.logins?.window == nil
            && !name.trimmingCharacters(in: .whitespaces).isEmpty && !username.trimmingCharacters(in: .whitespaces).isEmpty
            && (!password.isEmpty || (existing?.hasPassword == true && username == existing?.username))
    }

    private func submit() {
        busy = true
        problem = nil
        // A new sign-in allows agent tasks to ask for it, as the Settings sheet does
        // (agentAccess starts true there); each task still needs a fresh approval.
        let payload = LoginsSavePayload(id: existing?.id, name: name.trimmingCharacters(in: .whitespaces), loginURL: url,
                                        username: username, password: password.isEmpty ? nil : password,
                                        agentAccess: existing?.agentAccess ?? true)
        Task {
            state.clearError()
            if await state.connectAccount(payload) == nil { problem = state.lastError } else { password = "" }
            busy = false
        }
    }
}

/// The sign-in that is running now: what it does, and what it needs from the user.
struct SignInProgressView: View {
    let state: AppState
    let login: SiteLogin
    let window: LoginWindow
    @State private var code = ""
    @FocusState private var codeFocused: Bool
    @State private var busy = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            switch window.step {
            case nil: inWindow
            case "code": codeEntry
            case "number":
                title(L("Confirm on your phone"), "iphone.gen3")
                Text(L("Tap or enter this number on your phone.")).font(.callout)
                Text(window.number ?? "").font(.system(size: 64, weight: .bold, design: .rounded))
                    .frame(maxWidth: .infinity)
                    .accessibilityIdentifier("signIn.number")
                siteSays
            case "approve":
                title(L("Confirm on your phone"), "iphone.gen3")
                Text(L("Approve the sign-in request on your phone. This goes on by itself afterwards.")).font(.callout)
                siteSays
            case "choice":
                title(L("The site asks something"), "questionmark.circle")
                siteSays
                ForEach(window.choices, id: \.self) { choice in
                    Button(choice) { answer(.choice(choice)) }.disabled(busy)
                }
            case "captcha":
                title(L("The site wants to know that you are a person"), "person.crop.circle.badge.questionmark")
                Text(L("The app does not answer these checks for you. Open the window and answer it there; the sign-in goes on by itself afterwards."))
                    .font(.callout)
            case "refused":
                title(L("The site did not accept the sign-in"), "xmark.octagon")
                Text(L("Check the user name and the password, then try again.")).font(.callout)
                siteSays
            default:
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L("Signing in to \(login.name)…")).font(.headline)
                }
                Text(L("You do not have to do anything now. If the site asks for a second step, it appears here."))
                    .font(.callout).foregroundStyle(.secondary)
            }
            footer
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private func title(_ text: String, _ symbol: String) -> some View {
        Label(text, systemImage: symbol).font(.headline)
    }

    /// The site's words are shown as they are, and marked as the site's.
    @ViewBuilder private var siteSays: some View {
        if let message = window.message, !message.isEmpty {
            VStack(alignment: .leading, spacing: 2) {
                Text(L("From \(window.pageOrigin ?? login.origin):")).font(.caption2).foregroundStyle(.tertiary)
                Text(verbatim: message).font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var codeEntry: some View {
        title(L("Enter the verification code"), "lock.shield")
        if window.codeRefused {
            Text(L("The site did not accept that code. Enter a new one.")).font(.callout).foregroundStyle(.red)
        }
        HStack {
            SecureField(L("Verification code"), text: $code)
                .focused($codeFocused)
                .onAppear { codeFocused = true }
                .onSubmit(sendCode)
                .accessibilityIdentifier("signIn.code")
            Button(L("Confirm"), action: sendCode).buttonStyle(.borderedProminent)
                .disabled(busy || code.trimmingCharacters(in: .whitespaces).isEmpty)
        }
        Text(L("The code goes only to this site. It is not saved, and the AI never sees it."))
            .font(.caption).foregroundStyle(.secondary)
        siteSays
    }

    /// Without a saved password the user signs in in the window.
    @ViewBuilder private var inWindow: some View {
        HStack {
            ProgressView().controlSize(.small)
            Text(L("Sign in to \(login.name) in the Chromium window")).bold()
        }
        Text(window.signInForm ? L("Type what the site asks for in that window. It stays in the window.")
             : L("When the site shows that you are signed in, press “I'm signed in”."))
            .font(.caption).foregroundStyle(.secondary)
    }

    private var footer: some View {
        HStack {
            if window.step != nil, window.step != "working" {
                Menu(L("Other ways")) {
                    if window.step != "choice" {
                        ForEach(window.choices, id: \.self) { choice in Button(choice) { answer(.choice(choice)) } }
                        Divider()
                    }
                    Button(L("Open the window")) { answer(.showWindow) }
                    if !window.signInForm {
                        Button(L("I'm signed in")) { Task { await state.finishSignIn() } }
                    }
                }
                .fixedSize()
            }
            Spacer()
            if window.step == "captcha" {
                Button(L("Open the window")) { answer(.showWindow) }.buttonStyle(.borderedProminent)
            }
            Button(window.step == "refused" ? L("Back") : L("Cancel")) { Task { await state.finishSignIn(cancel: true) } }
            if window.step == nil {
                Button(L("I'm signed in")) { Task { await state.finishSignIn() } }
                    .buttonStyle(.borderedProminent)
                    .disabled(window.signInForm)
                    .accessibilityIdentifier("logins.finish")
            }
        }
    }

    private func sendCode() {
        let typed = code
        code = ""
        guard !typed.trimmingCharacters(in: .whitespaces).isEmpty else { return }
        answer(.code(typed))
    }

    private func answer(_ answer: SignInAnswer) {
        busy = true
        Task {
            await state.answerSignIn(answer)
            busy = false
        }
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
