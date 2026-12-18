import Darwin
import Foundation

/// Reads the per-launch IPC token written by the core (mode 0600, owned by us, not a symlink).
public enum TokenFile {
    public static func read(at url: URL) throws -> String {
        let fd = open(url.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {
            throw CoreClientError.tokenFile("cannot open \(url.path): \(String(cString: strerror(errno)))")
        }
        defer { close(fd) }
        var st = stat()
        guard fstat(fd, &st) == 0 else { throw CoreClientError.tokenFile("fstat failed") }
        guard (st.st_mode & S_IFMT) == S_IFREG else { throw CoreClientError.tokenFile("not a regular file") }
        guard st.st_uid == geteuid() else { throw CoreClientError.tokenFile("owned by another user") }
        guard (st.st_mode & 0o077) == 0 else {
            throw CoreClientError.tokenFile("permissions too open (\(String(st.st_mode & 0o777, radix: 8)))")
        }
        var buffer = [UInt8](repeating: 0, count: 1024)
        let n = Darwin.read(fd, &buffer, buffer.count)
        guard n > 0 else { throw CoreClientError.tokenFile("empty") }
        let token = String(decoding: buffer[0..<n], as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        let allowed = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")
        guard (32...256).contains(token.count), token.unicodeScalars.allSatisfy(allowed.contains) else {
            throw CoreClientError.tokenFile("malformed token")
        }
        return token
    }
}
