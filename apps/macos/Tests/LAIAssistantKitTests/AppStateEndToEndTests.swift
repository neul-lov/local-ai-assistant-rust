import AppKit
import Darwin
import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// End-to-end tests of the app layer (AppState + CoreConnection) against the real Rust core
// (core/target/{release,debug}/lai-core), real Python engine worker processes (core/engines, run
// from the repository's .venv) and real (tiny) MLX and GGUF models built by
// scripts/tiny_models.py. Nothing is mocked. Set up with `scripts/bootstrap.sh --test-models`.

enum Repo {
    static let root: URL = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent()
    /// The engines venv (`lai_engines` with the mlx/llama extras and the tiny-model writers).
    static let python = root.appendingPathComponent(".venv/bin/python")
    /// The Rust Agent Core: the release build, else the debug build.
    static let coreBinary: URL = {
        let release = root.appendingPathComponent("core/target/release/lai-core")
        if FileManager.default.isExecutableFile(atPath: release.path) { return release }
        return root.appendingPathComponent("core/target/debug/lai-core")
    }()
    static let tinyModelsScript = root.appendingPathComponent("scripts/tiny_models.py")
    /// Both the core binary and the engines venv exist.
    static var coreAvailable: Bool {
        FileManager.default.isExecutableFile(atPath: coreBinary.path) && FileManager.default.isExecutableFile(atPath: python.path)
    }
}

enum TestError: Error, CustomStringConvertible {
    case timeout(String)
    case setup(String)
    var description: String {
        switch self {
        case .timeout(let what): "timed out waiting for \(what)"
        case .setup(let what): what
        }
    }
}

func makeShortTempDir() throws -> URL {
    var template = Array("/tmp/laiui.XXXXXX".utf8CString)
    guard let ptr = mkdtemp(&template) else { throw POSIXError(.EIO) }
    return URL(fileURLWithPath: String(cString: ptr), isDirectory: true)
}

func run(_ executable: URL, _ arguments: [String], cwd: URL) throws {
    let process = Process()
    process.executableURL = executable
    process.arguments = arguments
    process.currentDirectoryURL = cwd
    process.standardOutput = FileHandle.nullDevice
    let errors = Pipe()
    process.standardError = errors
    try process.run()
    process.waitUntilExit()
    guard process.terminationStatus == 0 else {
        let message = String(decoding: errors.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        throw TestError.setup("\(arguments) failed: \(message)")
    }
}

func pidAlive(_ pid: Int) -> Bool { kill(pid_t(pid), 0) == 0 }

@MainActor
func waitFor(_ what: String, timeout: Double = 30, _ condition: @MainActor () async -> Bool) async throws {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if await condition() { return }
        try await Task.sleep(for: .milliseconds(50))
    }
    throw TestError.timeout(what)
}

/// A core base directory with the tiny models in its models folder, and an `AppState` that
/// launches (and supervises) the repository's `lai-core` binary.
@MainActor
final class Harness {
    let temp: URL
    let paths: CorePaths
    let command: CoreLauncher.Command
    private(set) var states: [AppState] = []

    static let small = InferenceParams(temperature: 0.7, topP: 0.95, topK: 40, contextLength: 512, maxTokens: 24)
    /// For a reply that is stopped: with the 1,024 tokens of the settings the tiny model may finish first.
    static let endless = SamplingOverrides(maxTokens: 20_000)

    init() throws {
        temp = try makeShortTempDir()
        paths = CorePaths(baseDir: temp.appendingPathComponent("b"))
        let models = paths.baseDir.appendingPathComponent("models")
        try FileManager.default.createDirectory(at: models, withIntermediateDirectories: true)
        try run(Repo.python, [Repo.tinyModelsScript.path, models.path], cwd: Repo.root)
        // The core runs its engine workers with $LAI_ENGINE_PYTHON (else <repo>/.venv/bin/python);
        // pin it to the venv that built the models. `CoreLauncher.launch` passes our environment on.
        if ProcessInfo.processInfo.environment["LAI_ENGINE_PYTHON"] == nil {
            setenv("LAI_ENGINE_PYTHON", Repo.python.path, 1)
        }
        command = CoreLauncher.Command(executable: Repo.coreBinary, arguments: ["serve", "--base-dir", paths.baseDir.path])
    }

    /// An app instance. `autoLaunch: false` models a second UI that only attaches to a running core.
    func app(autoLaunch: Bool = true) -> AppState {
        let state = AppState(connection: CoreConnection(paths: paths, options: .init(
            clientName: "swift-ui-tests", autoLaunch: autoLaunch, launchCommand: command, connectTimeout: 60, maxBackoff: 0.5
        )))
        states.append(state)
        return state
    }

    func connectedApp() async throws -> AppState {
        let state = app()
        state.start()
        try await waitFor("connection", timeout: 60) { state.phase.isConnected && !state.models.isEmpty && state.dashboard != nil }
        // The tiny test models answer nonsense: keep them from deciding to run tools in chat.
        await state.updateSettings(["chat.tools_enabled": .bool(false)])
        return state
    }

    var corePID: Int? {
        guard let text = try? String(contentsOf: paths.runDir.appendingPathComponent("core.lock"), encoding: .utf8) else { return nil }
        return Int(text.trimmingCharacters(in: .whitespacesAndNewlines))
    }

    func modelID(_ state: AppState, _ name: String) throws -> String {
        guard let model = state.models.first(where: { $0.path.map { URL(fileURLWithPath: $0).lastPathComponent == name } ?? false }) else {
            throw TestError.setup("model \(name) not listed: \(state.models.map(\.displayName))")
        }
        return model.id
    }

    func tearDown() async {
        for state in states.reversed() { await state.shutdown(terminateLaunchedCore: true) }
        // Anything still holding the lock was started by this harness.
        if let pid = corePID, pidAlive(pid) {
            kill(pid_t(pid), SIGTERM)
            for _ in 0..<200 where pidAlive(pid) { try? await Task.sleep(for: .milliseconds(50)) }
        }
        try? FileManager.default.removeItem(at: temp)
    }
}

/// Runs `body` with a fresh harness and always stops the processes it started.
@MainActor
func withHarness(_ body: @MainActor (Harness) async throws -> Void) async throws {
    let h = try Harness()
    do {
        try await body(h)
    } catch {
        await h.tearDown()
        throw error
    }
    await h.tearDown()
}

@Suite("App ↔ core end to end (real engines)", .serialized, .enabled(if: Repo.coreAvailable, "lai-core binary or engines .venv not found"))
@MainActor
struct AppStateEndToEndTests {
    @Test func uiIPCLoadStreamChatAndCancel() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        #expect(state.phase.isConnected)
        #expect(state.modelsDir == h.paths.baseDir.appendingPathComponent("models").path)
        // Catalog entries (Qwen3.5-9B, Gemma 4 12B) are listed but unavailable until their files exist.
        #expect(state.models.contains { $0.family == .qwen35_9b && !$0.available })
        #expect(state.models.contains { $0.family == .gemma4_12b && !$0.available })
        #expect(state.settings["ui.chat_hotkey"]?.stringValue == "control+option+space")

        // Load the MLX model through the UI path.
        let mlx = try h.modelID(state, "tiny-mlx")
        let status = await state.activate(modelID: mlx, params: Harness.small)
        #expect(state.lastError == nil, "\(state.lastError ?? "")")
        #expect(status?.state == .ready)
        #expect(status?.model?.engine == .mlx)
        #expect(state.modelStatus?.workerPID != nil)
        #expect((state.dashboard?.resources.reservedBytes ?? 0) > 0)

        // Streaming chat: the transcript is filled from chat.delta events, then finalised.
        var sawPartial = false
        let watcher = Task { @MainActor in
            while !Task.isCancelled {
                if let last = state.transcript.last, last.role == .assistant, last.streaming, !last.text.isEmpty { sawPartial = true }
                try? await Task.sleep(for: .milliseconds(2))
            }
        }
        await state.send("Hello there")
        watcher.cancel()
        #expect(state.transcript.count == 2)
        let reply = try #require(state.transcript.last)
        #expect(reply.role == .assistant && !reply.streaming)
        #expect(!reply.text.isEmpty)
        #expect(reply.finishReason == .stop || reply.finishReason == .length)
        #expect((reply.completionTokens ?? 0) > 0)
        #expect(state.sessionID != nil)
        _ = sawPartial  // timing-dependent with a tiny model; the deltas themselves are checked below

        // Cancel from the UI: a model that never stops, a large token budget.
        let endless = try h.modelID(state, "endless.gguf")
        var long = Harness.small
        long.maxTokens = 20_000
        long.contextLength = 32_768
        let switched = await state.activate(modelID: endless, params: long)
        #expect(switched?.model?.engine == .llamaCpp, "\(state.lastError ?? "")")
        let sending = Task { await state.send("Tell me everything", overrides: Harness.endless) }
        try await waitFor("streamed text") { state.isGenerating && state.transcript.last?.streaming == true && (state.transcript.last?.text.count ?? 0) > 20 }
        #expect(state.isGenerating)
        // The dashboard lists the running generation as a cancellable task.
        await state.refreshDashboard()
        #expect(state.dashboard?.tasks.contains { $0.kind == .generation && $0.cancellable } == true)
        state.cancelGeneration()
        await sending.value
        let cancelled = try #require(state.transcript.last)
        #expect(cancelled.finishReason == .cancelled)
        #expect(!cancelled.text.isEmpty)
        #expect(!state.isGenerating)
        #expect(state.lastError == nil)

        // The persisted history matches what the UI showed (partial reply included).
        await state.loadHistory()
        #expect(state.transcript.filter { $0.role == .user }.map(\.text) == ["Hello there", "Tell me everything"])
        }
    }

    @Test func dashboardCancelStopsARunningGeneration() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        var long = Harness.small
        long.maxTokens = 20_000
        long.contextLength = 32_768
        await state.activate(modelID: try h.modelID(state, "endless.gguf"), params: long)
        let sending = Task { await state.send("go on", overrides: Harness.endless) }
        try await waitFor("generation task") {
            await state.refreshDashboard()
            return state.dashboard?.tasks.contains { $0.kind == .generation } == true
        }
        let task = try #require(state.dashboard?.tasks.first { $0.kind == .generation })
        await state.cancelTask(task.id)
        await sending.value
        #expect(state.transcript.last?.finishReason == .cancelled)
        try await waitFor("task list empty") {
            await state.refreshDashboard()
            return state.dashboard?.tasks.isEmpty == true
        }
        }
    }

    @Test func modelSwitchingKeepsOneEngineAndRollsBackOnFailure() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        let mlx = try h.modelID(state, "tiny-mlx")
        let gguf = try h.modelID(state, "tiny.gguf")

        let first = try #require(await state.activate(modelID: mlx, params: Harness.small))
        let mlxPID = try #require(first.workerPID)
        let second = try #require(await state.activate(modelID: gguf, params: Harness.small))
        #expect(second.model?.id == gguf && second.model?.engine == .llamaCpp)
        let ggufPID = try #require(second.workerPID)
        #expect(ggufPID != mlxPID)
        try await waitFor("old engine exit") { !pidAlive(mlxPID) }
        // Exactly one model's memory is reserved after the switch.
        let leases = state.dashboard?.resources.leases ?? []
        #expect(Set(leases.map(\.owner)).count == 1)

        await state.send("Hi")
        #expect(state.transcript.last?.text.isEmpty == false)

        // A broken file fails to load: the previous model stays loaded and usable.
        let broken = h.paths.baseDir.appendingPathComponent("models/broken.gguf")
        let data = try Data(contentsOf: h.paths.baseDir.appendingPathComponent("models/tiny.gguf"))
        try data.prefix(data.count / 2).write(to: broken)
        await state.refreshModels()
        let brokenID = try h.modelID(state, "broken.gguf")
        let failed = await state.activate(modelID: brokenID, params: Harness.small)
        #expect(failed == nil)
        #expect(state.lastError != nil)
        state.clearError()
        #expect(state.modelStatus?.model?.id == gguf)
        #expect(state.modelStatus?.state == .ready)
        await state.send("Still there?")
        // The tiny model may end its reply at once.
        #expect(state.transcript.last?.role == .assistant && [.stop, .length].contains(state.transcript.last?.finishReason), "\(state.lastError ?? "")")

        // Unload frees the reservation.
        let unloaded = await state.unloadModel()
        #expect(unloaded?.state == .unloaded)
        #expect(state.dashboard?.resources.reservedBytes == 0)
        }
    }

    @Test func fifteenGigabyteCapIsEnforcedFromTheUI() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        let gb = 1_000_000_000

        // A sparse 16 GB GGUF: real header, file size counted as weights.
        let source = h.paths.baseDir.appendingPathComponent("models/tiny.gguf")
        let huge = h.paths.baseDir.appendingPathComponent("models/huge.gguf")
        try FileManager.default.copyItem(at: source, to: huge)
        let handle = try FileHandle(forWritingTo: huge)
        try handle.truncate(atOffset: UInt64(16 * gb))
        try handle.close()
        await state.refreshModels()
        let hugeID = try h.modelID(state, "huge.gguf")

        let estimate = try #require(await state.estimate(modelID: hugeID, params: Harness.small))
        #expect(estimate.totalBytes > 15 * gb)
        #expect(estimate.budgetBytes == 15 * gb)
        #expect(!estimate.fits)

        // Load a small model first; the refused switch must keep it.
        await state.activate(modelID: try h.modelID(state, "tiny-mlx"), params: Harness.small)
        let pid = state.modelStatus?.workerPID
        let refused = await state.activate(modelID: hugeID, params: Harness.small)
        #expect(refused == nil)
        #expect(state.lastError?.localizedCaseInsensitiveContains("memory") == true || state.lastError?.contains("budget") == true,
                "\(state.lastError ?? "")")
        state.clearError()
        #expect(state.modelStatus?.state == .ready)
        #expect(state.modelStatus?.workerPID == pid)
        #expect(state.dashboard?.resources.hardCapBytes == 15 * gb)
        #expect((state.dashboard?.resources.reservedBytes ?? .max) < 15 * gb)

        // The budget can be lowered from settings but never raised above the hard cap.
        #expect(await state.updateSettings(["resources.model_memory_budget_bytes": .number(Double(16 * gb))]) == false)
        #expect(state.lastError != nil)
        state.clearError()
        #expect(await state.updateSettings(["resources.model_memory_budget_bytes": .number(Double(4 * gb))]))
        await state.refreshDashboard()
        #expect(state.dashboard?.resources.budgetBytes == 4 * gb)
        #expect(await state.updateSettings(["resources.model_memory_budget_bytes": .number(Double(15 * gb))]))
        }
    }

    @Test func backgroundPersistenceAcrossUIDisconnectAndCoreCrash() async throws {
        try await withHarness { h in
        let ui = try await h.connectedApp()
        await ui.activate(modelID: try h.modelID(ui, "tiny.gguf"), params: Harness.small)
        await ui.send("Remember this")
        let session = try #require(ui.sessionID)
        let enginePID = try #require(ui.modelStatus?.workerPID)
        let corePID = try #require(h.corePID)

        // 1. The UI goes away without stopping the core (chat closed / app UI detached):
        //    the core, the loaded model and its engine process keep running.
        await ui.shutdown(terminateLaunchedCore: false)
        #expect(pidAlive(corePID))
        #expect(pidAlive(enginePID))
        try await Task.sleep(for: .milliseconds(500))

        let again = h.app(autoLaunch: false)
        again.start()
        try await waitFor("re-attach") { again.phase.isConnected && again.dashboard != nil && again.sessionID != nil }
        #expect(h.corePID == corePID)
        #expect(again.modelStatus?.state == .ready)
        #expect(again.modelStatus?.workerPID == enginePID)
        #expect(again.sessionID == session)
        #expect(again.transcript.first?.text == "Remember this")
        await again.send("Are you still loaded?")
        #expect(again.transcript.last?.role == .assistant && again.transcript.last?.text.isEmpty == false)
        await again.shutdown(terminateLaunchedCore: false)

        // 2. The core crashes: the supervisor of an app that may launch the core brings it back
        //    and reconnects; history survives in the database.
        let supervised = h.app(autoLaunch: true)
        supervised.start()
        try await waitFor("connect") { supervised.phase.isConnected && supervised.dashboard != nil }
        #expect(await supervised.connection.connectCount == 1)
        kill(pid_t(corePID), SIGKILL)
        try await waitFor("core relaunch", timeout: 60) {
            if let pid = h.corePID, pid != corePID, supervised.phase.isConnected { return true }
            return false
        }
        #expect(await supervised.connection.connectCount >= 2)
        #expect(await supervised.connection.launchedCore)
        // The engine of the killed core does not outlive it.
        try await waitFor("orphaned engine exit", timeout: 20) { !pidAlive(enginePID) }
        try await waitFor("history after restart") {
            await supervised.loadHistory()
            return supervised.transcript.contains { $0.text == "Are you still loaded?" }
        }
        #expect(supervised.sessionID == session)
        // The new core starts without a model (load_on_startup is off by default) and loads again on request.
        await supervised.refreshDashboard()
        #expect(supervised.modelStatus?.state == .unloaded)
        let reloaded = await supervised.activate(modelID: try h.modelID(supervised, "tiny.gguf"), params: Harness.small)
        #expect(reloaded?.state == .ready)

        // 3. Quitting the app stops the core it launched (and with it the engine).
        let newCore = try #require(h.corePID)
        let newEngine = try #require(supervised.modelStatus?.workerPID)
        await supervised.shutdown(terminateLaunchedCore: true)
        #expect(!pidAlive(newCore))
        try await waitFor("engine exit") { !pidAlive(newEngine) }
        }
    }

    @Test func sleepAndWakeFromWorkspaceNotifications() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        var long = Harness.small
        long.maxTokens = 20_000
        long.contextLength = 32_768
        await state.activate(modelID: try h.modelID(state, "endless.gguf"), params: long)
        let enginePID = try #require(state.modelStatus?.workerPID)

        // The same observer the app installs, on a private notification center.
        let center = NotificationCenter()
        let monitor = PowerMonitor(center: center) { event in await state.power(event) }
        defer { monitor.invalidate() }

        let sending = Task { await state.send("keep talking", overrides: Harness.endless) }
        try await waitFor("streaming") { state.isGenerating && state.transcript.last?.streaming == true && (state.transcript.last?.text.count ?? 0) > 10 }
        center.post(name: NSWorkspace.willSleepNotification, object: nil)
        await sending.value
        #expect(state.transcript.last?.finishReason == .cancelled)
        try await waitFor("suspended") {
            await state.refreshDashboard()
            return state.dashboard?.suspended == true
        }
        // While asleep new generations are refused with a retryable error.
        await state.send("are you awake?")
        #expect(state.lastError?.contains("try again") == true, "\(state.lastError ?? "")")
        state.clearError()

        center.post(name: NSWorkspace.didWakeNotification, object: nil)
        try await waitFor("resumed") {
            await state.refreshDashboard()
            return state.dashboard?.suspended == false
        }
        #expect(state.modelStatus?.workerPID == enginePID)
        #expect(state.modelStatus?.state == .ready)
        var short = SamplingOverrides()
        short.maxTokens = 8
        await state.send("hello again", overrides: short)
        #expect(state.transcript.last?.role == .assistant && state.transcript.last?.text.isEmpty == false)
        }
    }

    @Test func settingsRoundTripThroughTheUILayer() async throws {
        try await withHarness { h in
        let state = try await h.connectedApp()
        var seen: [String: JSONValue] = [:]
        state.onSettingChange { key, value in seen[key] = value }
        #expect(seen["ui.appearance"] == .string("system"))

        #expect(await state.updateSettings([
            "ui.appearance": .string("dark"),
            "inference.temperature": .number(0.3),
            "inference.context_length": .number(4096),
            "screen.excluded_apps": .array([.string("com.example.Secret")]),
        ]))
        #expect(seen["ui.appearance"] == .string("dark"))
        #expect(state.inferenceParamsFromSettings()?.contextLength == 4096)
        #expect(state.inferenceParamsFromSettings()?.temperature == 0.3)

        // Invalid values are rejected by the core and nothing changes.
        #expect(await state.updateSettings(["ui.appearance": .string("purple")]) == false)
        #expect(state.setting("ui.appearance") == .string("dark"))
        state.clearError()

        // Values persist: a fresh app instance reads them back.
        let other = h.app(autoLaunch: false)
        other.start()
        try await waitFor("second app") { other.phase.isConnected && !other.settings.isEmpty }
        #expect(other.setting("ui.appearance") == .string("dark"))
        #expect(other.setting("screen.excluded_apps") == .array([.string("com.example.Secret")]))
        #expect(other.settingDefinitions["resources.model_memory_budget_bytes"] != nil)
        }
    }
}
