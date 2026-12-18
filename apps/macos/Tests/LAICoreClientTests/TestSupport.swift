import Foundation

enum Repo {
    /// Repository root, derived from this source file's location (Tests/LAICoreClientTests/…).
    static let root: URL = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent()

    static let examplesDir = root.appendingPathComponent("schemas/ipc/v1/examples")
    static let python = root.appendingPathComponent(".venv/bin/python")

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
