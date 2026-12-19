import Foundation

enum Repo {
    /// Repository root, derived from this source file's location (Tests/LAICoreClientTests/…).
    static let root: URL = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent()

    static let examplesDir = root.appendingPathComponent("schemas/ipc/v1/examples")
    /// The Rust Agent Core built by `cd core && cargo build --release` (or the debug build).
    static let coreBinary: URL = {
        let release = root.appendingPathComponent("core/target/release/lai-core")
        if FileManager.default.isExecutableFile(atPath: release.path) { return release }
        return root.appendingPathComponent("core/target/debug/lai-core")
    }()
    static var coreAvailable: Bool { FileManager.default.isExecutableFile(atPath: coreBinary.path) }

    static func example(_ type: String) throws -> Data {
        try Data(contentsOf: examplesDir.appendingPathComponent("\(type).json"))
    }

    static func jsonObject(_ data: Data) throws -> [String: Any] {
        try JSONSerialization.jsonObject(with: data) as! [String: Any]
    }

    static func data(_ object: [String: Any]) throws -> Data {
        try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])
    }
}

/// Short private temp directory (Unix socket paths are limited to 104 bytes on macOS).
func makeShortTempDir() throws -> URL {
    var template = Array("/tmp/laiswift.XXXXXX".utf8CString)
    guard let ptr = mkdtemp(&template) else { throw POSIXError(.EIO) }
    return URL(fileURLWithPath: String(cString: ptr), isDirectory: true)
}
