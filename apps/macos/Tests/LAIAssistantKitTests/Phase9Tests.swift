import Darwin
import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 9: launch-mode detection, the app lifecycle against the real core (start, sleep, wake,
// core crash and relaunch, shutdown) and leak checks of the app layer (retain cycles of
// AppState / CoreConnection, subprocesses and descriptors left after shutdown).

@Suite("Phase 9: core launch mode")
struct CoreLaunchModeTests {
    private func bundle(core: Bool, plist: Bool) throws -> URL {
        let root = try makeShortTempDir().appendingPathComponent("LocalAIAssistant.app")
        let macos = root.appendingPathComponent("Contents/MacOS")
        let agents = root.appendingPathComponent("Contents/Library/LaunchAgents")
        try FileManager.default.createDirectory(at: macos, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: agents, withIntermediateDirectories: true)
        if core {
            let binary = macos.appendingPathComponent("lai-core")
            FileManager.default.createFile(atPath: binary.path, contents: Data("#!/bin/sh\n".utf8),
                                           attributes: [.posixPermissions: 0o755])
        }
        if plist {
            FileManager.default.createFile(atPath: agents.appendingPathComponent(CoreLaunchMode.agentPlistName).path,
                                           contents: Data("<plist/>".utf8))
        }
        return root
    }

    @Test func aPackagedBundleIsLaunchAgentMode() throws {
        let app = try bundle(core: true, plist: true)
        #expect(CoreLaunchMode.detect(bundleURL: app, environment: [:]) == .launchAgent)
        // The developer can force either mode.
        #expect(CoreLaunchMode.detect(bundleURL: app, environment: ["LAI_LAUNCH_MODE": "app"]) == .appManaged)
        try? FileManager.default.removeItem(at: app.deletingLastPathComponent())
    }

    @Test func anythingElseIsAppManaged() throws {
        let noPlist = try bundle(core: true, plist: false)
        #expect(CoreLaunchMode.detect(bundleURL: noPlist, environment: [:]) == .appManaged)
        let noCore = try bundle(core: false, plist: true)
        #expect(CoreLaunchMode.detect(bundleURL: noCore, environment: [:]) == .appManaged)
        // `swift run` / Xcode: the executable's folder is not an .app bundle.
        let folder = URL(fileURLWithPath: "/tmp/build/debug")
        #expect(CoreLaunchMode.detect(bundleURL: folder, environment: [:]) == .appManaged)
        #expect(CoreLaunchMode.detect(bundleURL: folder, environment: ["LAI_LAUNCH_MODE": "launchagent"]) == .launchAgent)
        try? FileManager.default.removeItem(at: noPlist.deletingLastPathComponent())
        try? FileManager.default.removeItem(at: noCore.deletingLastPathComponent())
    }

    @Test func theShippedPlistMatchesTheModeConstants() throws {
        let plist = Repo.root.appendingPathComponent("packaging/macos/\(CoreLaunchMode.agentPlistName)")
        let data = try Data(contentsOf: plist)
        let dict = try #require(try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any])
        #expect(dict["Label"] as? String == CoreLaunchMode.agentLabel)
        #expect(dict["BundleProgram"] as? String == "Contents/MacOS/lai-core")
        #expect((dict["ProgramArguments"] as? [String])?.contains("serve") == true)
        #expect(dict["RunAtLoad"] as? Bool == true)
        let keepAlive = try #require(dict["KeepAlive"] as? [String: Any])
        #expect(keepAlive["SuccessfulExit"] as? Bool == false)
    }
}

/// Every live (non-zombie) process and its parent (`ps`).
func processParents() -> [Int32: Int32] {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/ps")
    process.arguments = ["-A", "-o", "pid=,ppid=,stat="]
    let pipe = Pipe()
    process.standardOutput = pipe
    try? process.run()
    let output = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
    process.waitUntilExit()
    var parents: [Int32: Int32] = [:]
    for line in output.split(separator: "\n") {
        let parts = line.split(separator: " ", omittingEmptySubsequences: true)
        guard parts.count >= 3, let pid = Int32(parts[0]), let ppid = Int32(parts[1]), !parts[2].hasPrefix("Z") else { continue }
        parents[pid] = ppid
    }
    return parents
}

/// `root` and its live descendants. The leak checks follow one core's own process tree, not every
/// child of the test process: other suites run in parallel and have cores and helpers of their own.
func processTree(of root: Int) -> Set<Int32> {
    let parents = processParents()
    guard parents[Int32(root)] != nil else { return [] }
    var found: Set<Int32> = [Int32(root)]
    var frontier = [Int32(root)]
    while let parent = frontier.popLast() {
        for (child, ppid) in parents where ppid == parent && found.insert(child).inserted { frontier.append(child) }
    }
    return found
}

/// Those of `pids` that still run (also when they were orphaned to launchd).
func stillRunning(_ pids: Set<Int32>) -> Set<Int32> { pids.intersection(processParents().keys) }

/// Open file descriptors of this process.
func openDescriptorCount() -> Int {
    (try? FileManager.default.contentsOfDirectory(atPath: "/dev/fd").count) ?? -1
}

@Suite("Phase 9: lifecycle and leaks (real core)", .serialized,
       .enabled(if: Repo.coreAvailable, "lai-core binary or engines .venv not found"))
@MainActor
struct Phase9LifecycleTests {
    @Test func sleepWakeCrashRelaunchAndShutdown() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let firstPID = try #require(h.corePID)

            // Sleep and wake: the core acknowledges both and the connection stays up.
            #expect(await state.power(.sleep) != nil)
            #expect(await state.power(.wake) != nil)
            #expect(state.phase.isConnected)

            var started = processTree(of: firstPID)
            #expect(started.contains(Int32(firstPID)))

            // The core crashes: the app notices, relaunches it (development mode) and reconnects.
            kill(pid_t(firstPID), SIGKILL)
            try await waitFor("relaunch", timeout: 60) {
                guard let pid = h.corePID, pid != firstPID, pidAlive(pid) else { return false }
                return state.phase.isConnected
            }

            // Shutdown stops the core the app launched; nothing either core started is left.
            let secondPID = try #require(h.corePID)
            started.formUnion(processTree(of: secondPID))
            #expect(started.contains(Int32(secondPID)))
            await state.shutdown(terminateLaunchedCore: true)
            try await waitFor("no subprocesses", timeout: 30) { stillRunning(started).isEmpty }
            #expect(!FileManager.default.fileExists(atPath: h.paths.socketURL.path))
        }
    }

    @Test func appStateAndConnectionAreReleasedAfterShutdown() async throws {
        weak var weakState: AppState?
        weak var weakConnection: CoreConnection?
        let descriptorsBefore = openDescriptorCount()
        var started: Set<Int32> = []
        try await withHarness { h in
            for round in 0..<5 {
                let state = try await h.connectedApp()
                await state.send("round \(round)")
                started.formUnion(processTree(of: try #require(h.corePID)))
                await state.shutdown(terminateLaunchedCore: round == 4)
                weakState = state
                weakConnection = state.connection
            }
        }
        // `withHarness` dropped its references; nothing else may keep them alive (retain cycles
        // through closures, observers or tasks would).
        for _ in 0..<50 where weakState != nil || weakConnection != nil {
            try await Task.sleep(for: .milliseconds(100))
        }
        #expect(weakState == nil, "AppState leaked (retain cycle)")
        #expect(weakConnection == nil, "CoreConnection leaked (retain cycle)")
        #expect(!started.isEmpty)
        #expect(stillRunning(started).isEmpty, "subprocesses left: \(stillRunning(started))")
        #expect(openDescriptorCount() <= descriptorsBefore + 2, "descriptors grew")
    }
}
