import Foundation
@testable import LAIAssistantKit
import LAICoreClient
import Testing

/// The whole sign-in through the app's own calls: real core, real Keychain, a real Chromium window
/// and a sign-in page on this Mac. It opens a window for a moment and writes (then removes) two
/// Keychain items, so it runs only with LAI_TEST_WEBSITE_LOGIN=1.
@Suite("Website sign-in end to end", .serialized,
       .enabled(if: Repo.coreAvailable && ProcessInfo.processInfo.environment["LAI_TEST_WEBSITE_LOGIN"] == "1"))
@MainActor
struct WebsiteLoginEndToEndTests {
    /// Password, then a code; nothing on it submits by itself.
    private static let site = """
    import http.server, sys
    FORM = b'''<title>Sign in</title><form method="post"><input type="email" name="user"><input type="password" name="pass"><button>Sign in</button></form>'''
    CODE = b'''<h1>Verification</h1><form method="post"><input name="otp" autocomplete="one-time-code"><button>Verify</button></form>'''
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a): pass
        def send(self, code, body=b'', **headers):
            self.send_response(code)
            for k, v in headers.items(): self.send_header(k.replace('_', '-'), v)
            self.send_header('Content-Type', 'text/html'); self.send_header('Content-Length', str(len(body)))
            self.end_headers(); self.wfile.write(body)
        def do_GET(self): self.send(200, FORM if self.path == '/login' else CODE if self.path == '/verify' else b'<h1>Signed in</h1>')
        def do_POST(self):
            body = self.rfile.read(int(self.headers['Content-Length']))
            if b'pass=test-only-pw' in body: self.send(303, Location='/verify')
            elif b'otp=135792' in body: self.send(303, Set_Cookie='sid=test-session; HttpOnly', Location='/home')
            else: self.send(403)
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), H)
    print(server.server_address[1], flush=True)
    server.serve_forever()
    """

    private func inKeychain(_ service: String) -> Bool {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/security")
        p.arguments = ["find-generic-password", "-s", service] // attributes only, never the value
        p.standardOutput = Pipe()
        p.standardError = Pipe()
        try? p.run()
        p.waitUntilExit()
        return p.terminationStatus == 0
    }

    @Test func passwordAndSessionStayInTheKeychain() async throws {
        let server = Process()
        let output = Pipe()
        server.executableURL = Repo.python
        server.arguments = ["-c", Self.site]
        server.standardOutput = output
        try server.run()
        defer { server.terminate() }
        let port = try #require(String(data: output.fileHandleForReading.availableData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines))

        try await withHarness { h in
            let state = try await h.connectedApp()
            // As the sign-in box of a chat does it: save, then open the window.
            let opened = await state.connectAccount(LoginsSavePayload(id: nil, name: "Local test", loginURL: "http://127.0.0.1:\(port)/login",
                                                                      username: "tester@example.com", password: "test-only-pw", agentAccess: true))
            let login = try #require(state.logins?.logins.first)
            #expect(opened == login.id)
            let id = login.id.uuidString.lowercased()
            #expect(login.hasPassword && login.signedInAt == nil)
            #expect(inKeychain("com.localaiassistant.accounts.login.\(id)"))

            #expect(state.lastError == nil)
            try await waitFor("the site asks for a code", timeout: 30) {
                await state.refreshLogins()
                return state.logins?.window?.step == "code"
            }
            #expect(state.logins?.window?.hidden == true)
            #expect(await state.answerSignIn(.code("135 792")))
            try await waitFor("signed in without any more help", timeout: 30) {
                await state.refreshLogins()
                return state.logins?.window == nil
            }
            #expect(state.lastError == nil)
            #expect(state.logins?.window == nil)
            #expect(state.logins?.logins.first?.signedInAt != nil)
            #expect(inKeychain("com.localaiassistant.accounts.session.\(id)"))

            // Neither secret is in any file the core wrote (database, journal, logs).
            let files = FileManager.default.enumerator(at: h.paths.baseDir, includingPropertiesForKeys: [.isRegularFileKey])
            var read = 0
            while let file = files?.nextObject() as? URL {
                guard !file.path.contains("/models/"), let data = try? Data(contentsOf: file) else { continue }
                read += 1
                #expect(data.range(of: Data("test-only-pw".utf8)) == nil && data.range(of: Data("test-session".utf8)) == nil && data.range(of: Data("135792".utf8)) == nil, "\(file.lastPathComponent)")
            }
            #expect(read > 1)

            await state.signOut(login.id)
            #expect(state.logins?.logins.first?.signedInAt == nil)
            #expect(!inKeychain("com.localaiassistant.accounts.session.\(id)"))
            await state.deleteLogin(login.id)
            #expect(state.logins?.logins.isEmpty == true)
            #expect(!inKeychain("com.localaiassistant.accounts.login.\(id)"))
        }
    }
}
