import Foundation

/// Filesystem layout shared with the Python core (`AppSettings` derived paths).
public struct CorePaths: Sendable, Equatable {
    public var baseDir: URL

    public init(baseDir: URL) { self.baseDir = baseDir }

    /// `~/Library/Application Support/LocalAIAssistant`, or `$LAI_BASE_DIR` if set.
    public static func resolve(environment: [String: String] = ProcessInfo.processInfo.environment) -> CorePaths {
        if let custom = environment["LAI_BASE_DIR"], !custom.isEmpty {
            return CorePaths(baseDir: URL(fileURLWithPath: (custom as NSString).expandingTildeInPath))
        }
        let support = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/LocalAIAssistant", isDirectory: true)
        return CorePaths(baseDir: support)
    }

    public var runDir: URL { baseDir.appendingPathComponent("run", isDirectory: true) }
    public var socketURL: URL { runDir.appendingPathComponent("core.sock") }
    public var tokenURL: URL { runDir.appendingPathComponent("core.token") }
    public var logFile: URL { baseDir.appendingPathComponent("logs/core.log") }
}
