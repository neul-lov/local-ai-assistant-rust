import Foundation

/// The JSON-lines request loop. Requests are handled one at a time, in order (the core sends one
/// capture at a time anyway). When stdin closes — the core exited or stopped the helper — the
/// helper exits, so it never outlives the core.
public final class HelperServer: Sendable {
    public let engine: CaptureEngine
    public let keychain: SecretVault
    public let version: String

    public init(engine: CaptureEngine = CaptureEngine(), keychain: SecretVault = SystemKeychain(),
                version: String = "1.0") {
        self.engine = engine
        self.keychain = keychain
        self.version = version
    }

    /// Read stdin on a background thread until EOF; the caller keeps the main run loop running.
    public func start() {
        let thread = Thread { [self] in
            self.readLoop()
        }
        thread.name = "LAINativeHelper.stdin"
        thread.start()
    }

    private func readLoop() {
        while let line = readLine(strippingNewline: true) {
            if line.isEmpty { continue }
            let box = ReplyBox()
            let done = DispatchSemaphore(value: 0)
            Task.detached { [self] in
                box.set(await self.respond(to: Data(line.utf8)))
                done.signal()
            }
            done.wait()
            guard let reply = box.get() else { continue }
            FileHandle.standardOutput.write(reply.0)
            if reply.1 { exit(0) }
        }
        exit(0)
    }

    /// The reply line (with its newline) for one request line, and whether to exit after it.
    public func respond(to line: Data) async -> (Data, Bool)? {
        let decoder = JSONDecoder()
        guard let header = try? decoder.decode(RequestHeader.self, from: line) else { return nil }
        do {
            switch header.op {
            case "hello":
                return (try encodeOK(header.id, Hello(protocol: helperProtocolVersion,
                                                      pid: Int(ProcessInfo.processInfo.processIdentifier),
                                                      version: version)), false)
            case "permissions":
                return (try encodeOK(header.id, engine.permissions.current()), false)
            case "request_permission":
                let args = try decoder.decode(WithArgs<PermissionArgs>.self, from: line).args
                let granted = engine.permissions.request(args.permission)
                return (try encodeOK(header.id, Granted(granted: granted)), false)
            case "frontmost":
                return (try encodeOK(header.id, engine.frontmost.frontmost()), false)
            case "capture":
                let request = try decoder.decode(WithArgs<CaptureRequest>.self, from: line).args
                return (try encodeOK(header.id, try await engine.capture(request)), false)
            case "keychain_set":
                let args = try decoder.decode(WithArgs<KeychainSetArgs>.self, from: line).args
                try KeychainNames.checkService(args.service)
                try KeychainNames.checkAccount(args.account)
                guard !args.secret.isEmpty else { throw HelperError("invalid", "an empty secret cannot be stored") }
                try keychain.set(service: args.service, account: args.account, secret: args.secret)
                return (try encodeOK(header.id, Empty()), false)
            case "keychain_get":
                let args = try decoder.decode(WithArgs<KeychainItemArgs>.self, from: line).args
                try KeychainNames.checkService(args.service)
                try KeychainNames.checkAccount(args.account)
                let secret = try keychain.get(service: args.service, account: args.account)
                return (try encodeOK(header.id, SecretReply(secret: secret)), false)
            case "keychain_delete":
                let args = try decoder.decode(WithArgs<KeychainServiceArgs>.self, from: line).args
                try KeychainNames.checkService(args.service)
                let deleted = try keychain.deleteService(args.service)
                return (try encodeOK(header.id, Deleted(deleted: deleted)), false)
            case "shutdown":
                return (try encodeOK(header.id, Empty()), true)
            default:
                return (encodeError(header.id, HelperError("invalid", "unknown operation \(header.op)")), false)
            }
        } catch let error as HelperError {
            return (encodeError(header.id, error), false)
        } catch is DecodingError {
            return (encodeError(header.id, HelperError("invalid", "malformed arguments for \(header.op)")), false)
        } catch {
            return (encodeError(header.id, HelperError("error", String(describing: error))), false)
        }
    }

    private func encodeOK<T: Encodable>(_ id: UInt64, _ result: T) throws -> Data {
        var data = try JSONEncoder().encode(OKReply(id: id, result: result))
        data.append(0x0A)
        return data
    }

    private func encodeError(_ id: UInt64, _ error: HelperError) -> Data {
        let body = ErrorReply(id: id, error: ErrorBody(code: error.code, message: String(error.message.prefix(1000))))
        var data = (try? JSONEncoder().encode(body)) ?? Data(#"{"id":\#(id),"ok":false,"error":{"code":"error","message":"encoding failed"}}"#.utf8)
        data.append(0x0A)
        return data
    }
}

private struct RequestHeader: Decodable { let id: UInt64; let op: String }
private struct WithArgs<T: Decodable>: Decodable { let args: T }
private struct PermissionArgs: Decodable { let permission: NativePermission }
private struct Hello: Encodable { let `protocol`: Int; let pid: Int; let version: String }
private struct Granted: Encodable { let granted: Bool }
private struct Empty: Encodable {}
private struct KeychainSetArgs: Decodable { let service: String; let account: String; let secret: String }
private struct KeychainItemArgs: Decodable { let service: String; let account: String }
private struct KeychainServiceArgs: Decodable { let service: String }
/// `secret` is left out when there is none (the core reads a missing key as "no item").
private struct SecretReply: Encodable {
    let secret: String?
    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: Key.self)
        try c.encodeIfPresent(secret, forKey: .secret)
    }
    enum Key: String, CodingKey { case secret }
}
private struct Deleted: Encodable { let deleted: Int }
private struct OKReply<T: Encodable>: Encodable { let id: UInt64; var ok = true; let result: T }
private struct ErrorBody: Encodable { let code: String; let message: String }
private struct ErrorReply: Encodable { let id: UInt64; var ok = false; let error: ErrorBody }

private final class ReplyBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: (Data, Bool)?
    func set(_ v: (Data, Bool)?) { lock.withLock { value = v } }
    func get() -> (Data, Bool)? { lock.withLock { value } }
}
