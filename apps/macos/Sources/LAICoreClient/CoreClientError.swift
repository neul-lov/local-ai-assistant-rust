import Foundation

public enum CoreClientError: Error, Equatable, Sendable, CustomStringConvertible {
    case invalidMessage(String)
    case unsupportedProtocolVersion(Int)
    case unknownMessageType(String)
    case frameTooLarge(Int)
    case badFrame(String)
    case socket(String, errno: Int32)
    case socketPathTooLong(String)
    case peerRejected(uid: UInt32)
    case tokenFile(String)
    case connectionClosed
    case handshakeFailed(String)
    case remote(ErrorPayload)
    case timedOut(UUID)
    case unexpectedResponse(String)
    case launchFailed(String)

    public var description: String {
        switch self {
        case .invalidMessage(let m): "invalid message: \(m)"
        case .unsupportedProtocolVersion(let v): "unsupported protocol version \(v)"
        case .unknownMessageType(let t): "unknown message type \(t)"
        case .frameTooLarge(let n): "frame too large (\(n) bytes)"
        case .badFrame(let m): "bad frame: \(m)"
        case .socket(let op, let err): "\(op) failed: \(String(cString: strerror(err)))"
        case .socketPathTooLong(let p): "socket path too long: \(p)"
        case .peerRejected(let uid): "core socket is owned by another user (uid \(uid))"
        case .tokenFile(let m): "token file: \(m)"
        case .connectionClosed: "connection closed"
        case .handshakeFailed(let m): "handshake failed: \(m)"
        case .remote(let p): "\(p.code): \(p.message)"
        case .timedOut(let id): "request \(id) timed out"
        case .unexpectedResponse(let t): "unexpected response \(t)"
        case .launchFailed(let m): "could not launch core: \(m)"
        }
    }
}
