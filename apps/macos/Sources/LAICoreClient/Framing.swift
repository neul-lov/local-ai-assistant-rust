import Foundation

/// `uint32 big-endian length` + JSON body.
public enum Framing {
    public static let headerSize = 4

    public static func encode(_ body: Data, maxBytes: Int) throws -> Data {
        guard !body.isEmpty else { throw CoreClientError.badFrame("empty frame") }
        guard body.count <= maxBytes else { throw CoreClientError.frameTooLarge(body.count) }
        var length = UInt32(body.count).bigEndian
        var frame = Data(bytes: &length, count: headerSize)
        frame.append(body)
        return frame
    }

    public static func decodeLength(_ header: Data, maxBytes: Int) throws -> Int {
        guard header.count == headerSize else { throw CoreClientError.badFrame("short header") }
        let length = header.reduce(0) { ($0 << 8) | Int($1) }
        guard length > 0 else { throw CoreClientError.badFrame("empty frame") }
        guard length <= maxBytes else { throw CoreClientError.frameTooLarge(length) }
        return length
    }
}
