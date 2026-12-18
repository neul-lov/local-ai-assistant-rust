import Darwin
import Foundation

/// Blocking AF_UNIX stream socket. Never touches IP networking.
public final class UnixSocket: @unchecked Sendable {
    public let fd: Int32
    private let writeLock = NSLock()
    private let stateLock = NSLock()
    private var closed = false

    init(fd: Int32) { self.fd = fd }

    public static func connect(path: String) throws -> UnixSocket {
        var addr = sockaddr_un()
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = Array(path.utf8)
        guard bytes.count < maxLen else { throw CoreClientError.socketPathTooLong(path) }
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw CoreClientError.socket("socket", errno: errno) }
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let result = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard result == 0 else {
            let err = errno
            Darwin.close(fd)
            throw CoreClientError.socket("connect", errno: err)
        }
        return UnixSocket(fd: fd)
    }

    /// Kernel-attested effective uid of the peer (the core process).
    public func peerUID() throws -> uid_t {
        var uid: uid_t = 0
        var gid: gid_t = 0
        guard getpeereid(fd, &uid, &gid) == 0 else { throw CoreClientError.socket("getpeereid", errno: errno) }
        return uid
    }

    /// Fails unless the peer runs as the current effective user.
    public func verifyPeerIsCurrentUser() throws {
        let uid = try peerUID()
        guard uid == geteuid() else { throw CoreClientError.peerRejected(uid: uid) }
    }

    public func setReceiveTimeout(seconds: Double?) {
        var tv = timeval()
        if let seconds {
            tv.tv_sec = Int(seconds)
            tv.tv_usec = Int32((seconds - Double(Int(seconds))) * 1_000_000)
        }
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
    }

    public func writeAll(_ data: Data) throws {
        writeLock.lock()
        defer { writeLock.unlock() }
        try data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
            var offset = 0
            while offset < raw.count {
                let n = Darwin.write(fd, raw.baseAddress!.advanced(by: offset), raw.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw CoreClientError.socket("write", errno: errno)
                }
                offset += n
            }
        }
    }

    public func readExactly(_ count: Int) throws -> Data {
        var buffer = Data(count: count)
        var offset = 0
        try buffer.withUnsafeMutableBytes { (raw: UnsafeMutableRawBufferPointer) in
            while offset < count {
                let n = Darwin.read(fd, raw.baseAddress!.advanced(by: offset), count - offset)
                if n == 0 { throw CoreClientError.connectionClosed }
                if n < 0 {
                    if errno == EINTR { continue }
                    if errno == EAGAIN || errno == EWOULDBLOCK {
                        throw CoreClientError.socket("read (timeout)", errno: errno)
                    }
                    throw CoreClientError.socket("read", errno: errno)
                }
                offset += n
            }
        }
        return buffer
    }

    public func readFrame(maxBytes: Int) throws -> Data {
        let header = try readExactly(Framing.headerSize)
        return try readExactly(try Framing.decodeLength(header, maxBytes: maxBytes))
    }

    public func writeFrame(_ body: Data, maxBytes: Int) throws {
        try writeAll(try Framing.encode(body, maxBytes: maxBytes))
    }

    public func close() {
        stateLock.lock()
        defer { stateLock.unlock() }
        guard !closed else { return }
        closed = true
        Darwin.shutdown(fd, SHUT_RDWR)
        Darwin.close(fd)
    }

    deinit { close() }
}
