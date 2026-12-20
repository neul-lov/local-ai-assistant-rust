import Darwin
import Foundation

/// Locates and launches the Rust Agent Core binary (`lai-core serve --base-dir <dir>`).
///
/// The core is a native executable built with `cd core && cargo build --release`. It starts the
/// Python model-engine workers (`core/engines`) itself; the app only launches `lai-core`.
public final class CoreLauncher: @unchecked Sendable {
    public struct Command: Sendable, Equatable {
        public var executable: URL
        public var arguments: [String]

        public init(executable: URL, arguments: [String]) {
            self.executable = executable
            self.arguments = arguments
        }
    }

    /// Workspace marker that identifies a repository checkout.
    public static let repoMarker = "core/Cargo.toml"
    /// Binaries tried in each repository root, in order: release build first, then debug build.
    public static let binaryCandidates = ["core/target/release/lai-core", "core/target/debug/lai-core"]

    private let lock = NSLock()
    private var process: Process?

    public init() {}

    /// Resolution order:
    /// 1. `$LAI_CORE_BINARY` (path of an executable that accepts `serve --base-dir <dir>`),
    /// 2. a repository checkout (a directory containing `core/Cargo.toml`) found by walking up from
    ///    `searchStart` (the app executable during development),
    /// 3. `$LAI_REPO_ROOT`.
    ///
    /// In each checkout `core/target/release/lai-core` is used, else `core/target/debug/lai-core`.
    /// Returns nil when no executable is found.
    public static func locate(
        paths: CorePaths,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        searchStart: URL? = Bundle.main.executableURL
    ) -> Command? {
        let args = ["serve", "--base-dir", paths.baseDir.path]
        let fm = FileManager.default
        if let binary = environment["LAI_CORE_BINARY"], !binary.isEmpty, fm.isExecutableFile(atPath: binary) {
            return Command(executable: URL(fileURLWithPath: binary), arguments: args)
        }
        var candidates: [URL] = []
        if var dir = searchStart?.deletingLastPathComponent() {
            while dir.path != "/" {
                candidates.append(dir)
                dir = dir.deletingLastPathComponent()
            }
        }
        if let root = environment["LAI_REPO_ROOT"], !root.isEmpty { candidates.append(URL(fileURLWithPath: root)) }
        for root in candidates {
            guard fm.fileExists(atPath: root.appendingPathComponent(repoMarker).path) else { continue }
            for relative in binaryCandidates {
                let binary = root.appendingPathComponent(relative)
                if fm.isExecutableFile(atPath: binary.path) {
                    return Command(executable: binary, arguments: args)
                }
            }
        }
        return nil
    }

    /// `LAINativeHelper` in the folder of the running executable, if it is there.
    public static func helperNextToApp() -> URL? {
        guard let dir = Bundle.main.executableURL?.deletingLastPathComponent() else { return nil }
        let helper = dir.appendingPathComponent("LAINativeHelper")
        return FileManager.default.isExecutableFile(atPath: helper.path) ? helper : nil
    }

    public var isRunning: Bool {
        lock.lock()
        defer { lock.unlock() }
        return process?.isRunning ?? false
    }

    public func launch(_ command: Command) throws {
        let process = Process()
        process.executableURL = command.executable
        process.arguments = command.arguments
        var env = ProcessInfo.processInfo.environment
        env["LAI_LOGGING__STDERR"] = "false"
        // The Screen Engine helper built next to the app (`swift build` puts both in one folder).
        // The core also looks in a checkout's build folders itself.
        if env["LAI_NATIVE_HELPER"] == nil, let helper = Self.helperNextToApp() {
            env["LAI_NATIVE_HELPER"] = helper.path
        }
        process.environment = env
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw CoreClientError.launchFailed(String(describing: error))
        }
        lock.lock()
        self.process = process
        lock.unlock()
    }

    /// Polls until the core has published its socket and token, or the process exits.
    public func waitUntilReady(paths: CorePaths, timeout: Double = 15) async throws {
        let deadline = Date().addingTimeInterval(timeout)
        let fm = FileManager.default
        while Date() < deadline {
            if fm.fileExists(atPath: paths.socketURL.path), fm.fileExists(atPath: paths.tokenURL.path) { return }
            let (exited, status) = exitState()
            if exited { throw CoreClientError.launchFailed("core exited with status \(status)") }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        throw CoreClientError.launchFailed("core did not become ready within \(Int(timeout))s")
    }

    private func exitState() -> (Bool, Int32) {
        lock.withLock {
            guard let process, !process.isRunning else { return (false, 0) }
            return (true, process.terminationStatus)
        }
    }

    /// Sends SIGTERM (graceful drain) to a core we launched; SIGKILL after `grace` seconds.
    public func terminate(grace: Double = 10) {
        lock.lock()
        let process = self.process
        self.process = nil
        lock.unlock()
        guard let process, process.isRunning else { return }
        let pid = process.processIdentifier
        // `Process.isRunning` is updated asynchronously and `waitUntilExit()` can block forever when it
        // is called from the main thread after the child was already reaped, so also ask the kernel.
        func alive() -> Bool { process.isRunning && kill(pid, 0) == 0 }
        kill(pid, SIGTERM)
        var deadline = Date().addingTimeInterval(grace)
        while alive() && Date() < deadline { usleep(20_000) }
        if alive() { kill(pid, SIGKILL) }
        deadline = Date().addingTimeInterval(5)
        while alive() && Date() < deadline { usleep(20_000) }
    }

    public var terminationStatus: Int32? {
        lock.lock()
        defer { lock.unlock() }
        guard let process, !process.isRunning else { return nil }
        return process.terminationStatus
    }
}
