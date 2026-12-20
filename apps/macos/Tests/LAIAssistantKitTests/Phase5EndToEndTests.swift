import Darwin
import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 5 through the app layer against the real core and the real LAINativeHelper (found by the
// core in apps/macos/.build): no helper process while capture is off, exactly one while it is on,
// none after switching off or after the core stops. Capturing itself needs the Screen Recording
// (and, with redaction on, Accessibility) permission for the process that runs the tests; without
// it the test checks that the core answers with a clear permission error instead.

enum NativeHelper {
    static let binary: URL? = {
        let build = Repo.root.appendingPathComponent("apps/macos/.build")
        return ["debug", "release", "arm64-apple-macosx/debug", "x86_64-apple-macosx/debug"]
            .map { build.appendingPathComponent($0).appendingPathComponent("LAINativeHelper") }
            .first { FileManager.default.isExecutableFile(atPath: $0.path) }
    }()
    static var available: Bool { binary != nil }

    /// Pids of LAINativeHelper processes whose parent is `parent`.
    static func children(of parent: Int) -> [Int] {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/ps")
        process.arguments = ["-axo", "pid=,ppid=,comm="]
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        guard (try? process.run()) != nil else { return [] }
        let output = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        process.waitUntilExit()
        return output.split(separator: "\n").compactMap { line in
            let parts = line.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: true)
            guard parts.count == 3, let pid = Int(parts[0]), Int(parts[1]) == parent,
                  parts[2].hasSuffix("LAINativeHelper") else { return nil }
            return pid
        }
    }
}

@Suite("Phase 5 screen engine against a live core", .serialized,
       .enabled(if: Repo.coreAvailable && NativeHelper.available, "lai-core, the engines .venv or LAINativeHelper not built"))
@MainActor
struct Phase5EndToEndTests {
    @Test func helperRunsOnlyWhileCaptureIsOnAndNeverOutlivesTheCore() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let core = try #require(h.corePID)
            await state.refreshScreen()
            let off = try #require(state.screen)
            #expect(!off.enabled && !off.helperRunning && off.available)
            #expect(off.permissions.screenRecording == nil)
            #expect(NativeHelper.children(of: core).isEmpty, "a helper runs while capture is off")
            // nothing can be captured while off
            #expect(await state.captureScreenNow() == nil)
            #expect(state.lastError?.contains("turned off") == true, "\(state.lastError ?? "")")
            state.clearError()

            #expect(await state.setScreenCapture(enabled: true))
            let on = try #require(state.screen)
            let pid = try #require(on.helperPID, "\(on)")
            #expect(NativeHelper.children(of: core) == [pid])
            #expect(on.permissions.screenRecording != nil && on.permissions.accessibility != nil)

            // a capture: real when the permissions are granted, a clear error otherwise
            let needsAX = state.setting("screen.redact_secure_fields")?.boolValue ?? true
            let permitted = on.permissions.screenRecording == true && (!needsAX || on.permissions.accessibility == true)
            let result = await state.captureScreenNow()
            if permitted {
                let captured = try #require(result, "\(state.lastError ?? "")")
                #expect([ScreenCaptureOutcome.captured, .unchanged, .excluded].contains(captured.outcome))
                if captured.outcome == .captured { #expect(captured.capture?.perceptualHash.count == 16) }
            } else {
                #expect(result == nil)
                #expect(state.lastError?.localizedCaseInsensitiveContains("permission") == true, "\(state.lastError ?? "")")
                state.clearError()
            }
            #expect(NativeHelper.children(of: core) == [pid], "one helper, reused")

            // off: the helper is gone, and so is every kept capture
            await state.setScreenCapture(enabled: false)
            try await waitFor("helper exit", timeout: 10) { !pidAlive(pid) }
            #expect(NativeHelper.children(of: core).isEmpty)
            #expect(state.screen?.history == 0)

            // on again, then the core stops: nothing is left behind
            await state.setScreenCapture(enabled: true)
            let second = try #require(state.screen?.helperPID)
            #expect(second != pid)
            await state.shutdown(terminateLaunchedCore: true)
            try await waitFor("core exit", timeout: 20) { !pidAlive(core) }
            try await waitFor("helper exit after core", timeout: 10) { !pidAlive(second) }
        }
    }
}
