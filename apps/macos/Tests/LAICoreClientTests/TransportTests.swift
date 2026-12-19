import Darwin
import Foundation
import Testing
@testable import LAICoreClient

@Suite("Framing, socket transport and token file")
struct TransportTests {
    @Test func framingEncodesBigEndianLength() throws {
        let frame = try Framing.encode(Data("abc".utf8), maxBytes: 16)
        #expect(Array(frame) == [0, 0, 0, 3, 0x61, 0x62, 0x63])
        #expect(try Framing.decodeLength(frame.prefix(4), maxBytes: 16) == 3)
    }

    @Test func framingRejectsOversizeAndEmpty() {
        #expect(throws: CoreClientError.frameTooLarge(17)) {
            try Framing.encode(Data(count: 17), maxBytes: 16)
        }
        #expect(throws: CoreClientError.frameTooLarge(17)) {
            try Framing.decodeLength(Data([0, 0, 0, 17]), maxBytes: 16)
        }
        #expect(throws: (any Error).self) { try Framing.decodeLength(Data([0, 0, 0, 0]), maxBytes: 16) }
        #expect(throws: (any Error).self) { try Framing.decodeLength(Data([0, 0, 1]), maxBytes: 16) }
    }

    @Test func socketPairFramesRoundTripAndPeerIsCurrentUser() throws {
        var fds: [Int32] = [0, 0]
        #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
        let a = UnixSocket(fd: fds[0])
        let b = UnixSocket(fd: fds[1])
        defer { a.close(); b.close() }
        // Larger than the socket buffer: the writer must run concurrently with the reader.
        let body = Data(repeating: 0x7A, count: 300_000)
        let writer = Thread { try? a.writeFrame(body, maxBytes: 1 << 20) }
        writer.start()
        #expect(try b.readFrame(maxBytes: 1 << 20) == body)
        #expect(try b.peerUID() == geteuid())
        try b.verifyPeerIsCurrentUser()
    }

    @Test func readFrameRejectsOversizeHeader() throws {
        var fds: [Int32] = [0, 0]
        #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
        let a = UnixSocket(fd: fds[0])
        let b = UnixSocket(fd: fds[1])
        defer { a.close(); b.close() }
        try a.writeAll(Data([0, 0x10, 0, 0]))
        #expect(throws: CoreClientError.frameTooLarge(0x100000)) { try b.readFrame(maxBytes: 1024) }
    }

    @Test func readOnClosedPeerReportsConnectionClosed() throws {
        var fds: [Int32] = [0, 0]
        #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
        let a = UnixSocket(fd: fds[0])
        let b = UnixSocket(fd: fds[1])
        a.close()
        defer { b.close() }
        #expect(throws: CoreClientError.connectionClosed) { try b.readFrame(maxBytes: 1024) }
    }

    @Test func connectRejectsOverlongPath() {
        let path = "/tmp/" + String(repeating: "x", count: 120)
        #expect(throws: CoreClientError.socketPathTooLong(path)) { try UnixSocket.connect(path: path) }
    }

    @Test func tokenFileChecks() throws {
        let dir = try makeShortTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let token = String(repeating: "A", count: 43)
        let url = dir.appendingPathComponent("core.token")
        try Data(token.utf8).write(to: url)

        chmod(url.path, 0o600)
        #expect(try TokenFile.read(at: url) == token)

        chmod(url.path, 0o644)
        #expect(throws: (any Error).self) { try TokenFile.read(at: url) }

        chmod(url.path, 0o600)
        let link = dir.appendingPathComponent("link.token")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: url)
        #expect(throws: (any Error).self) { try TokenFile.read(at: link) }

        try Data("bad token!".utf8).write(to: url)
        chmod(url.path, 0o600)
        #expect(throws: (any Error).self) { try TokenFile.read(at: url) }

        #expect(throws: (any Error).self) { try TokenFile.read(at: dir.appendingPathComponent("missing")) }
    }

    @Test func corePathsResolveFromEnvironment() {
        let paths = CorePaths.resolve(environment: ["LAI_BASE_DIR": "/tmp/lai-x"])
        #expect(paths.socketURL.path == "/tmp/lai-x/run/core.sock")
        #expect(paths.tokenURL.path == "/tmp/lai-x/run/core.token")
        let fallback = CorePaths.resolve(environment: [:])
        #expect(fallback.baseDir.path.hasSuffix("Library/Application Support/LocalAIAssistant"))
    }

    @Test func launcherLocatesRustCoreBinary() throws {
        let paths = CorePaths(baseDir: URL(fileURLWithPath: "/tmp/lai-x"))
        let args = ["serve", "--base-dir", "/tmp/lai-x"]
        // A scratch checkout: the workspace marker plus fake `lai-core` executables.
        let temp = try makeShortTempDir()
        defer { try? FileManager.default.removeItem(at: temp) }
        let repo = temp.appendingPathComponent("repo")
        let fm = FileManager.default
        func makeExecutable(_ relative: String) throws -> URL {
            let url = repo.appendingPathComponent(relative)
            try fm.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            #expect(fm.createFile(atPath: url.path, contents: Data("#!/bin/sh\n".utf8), attributes: [.posixPermissions: 0o755]))
            return url
        }
        let start = repo.appendingPathComponent("apps/macos/.build/debug/LocalAIAssistant")
        try fm.createDirectory(at: repo.appendingPathComponent("core"), withIntermediateDirectories: true)

        // No marker, no binary: nothing found.
        #expect(CoreLauncher.locate(paths: paths, environment: [:], searchStart: start) == nil)
        #expect(fm.createFile(atPath: repo.appendingPathComponent("core/Cargo.toml").path, contents: Data()))
        #expect(CoreLauncher.locate(paths: paths, environment: [:], searchStart: start) == nil)

        // The debug build is the fallback; the release build wins once it exists.
        let debug = try makeExecutable("core/target/debug/lai-core")
        var command = try #require(CoreLauncher.locate(paths: paths, environment: [:], searchStart: start))
        #expect(command.executable.path == debug.path)
        #expect(command.arguments == args)
        let release = try makeExecutable("core/target/release/lai-core")
        command = try #require(CoreLauncher.locate(paths: paths, environment: [:], searchStart: start))
        #expect(command.executable.path == release.path)

        // $LAI_REPO_ROOT is searched too.
        let elsewhere = URL(fileURLWithPath: "/usr/bin/true")
        command = try #require(CoreLauncher.locate(
            paths: paths, environment: ["LAI_REPO_ROOT": repo.path], searchStart: elsewhere))
        #expect(command.executable.path == release.path)

        // $LAI_CORE_BINARY comes first (when it names an executable).
        let custom = try makeExecutable("bin/lai-core")
        command = try #require(CoreLauncher.locate(
            paths: paths, environment: ["LAI_CORE_BINARY": custom.path], searchStart: start))
        #expect(command.executable.path == custom.path)
        #expect(command.arguments == args)
        command = try #require(CoreLauncher.locate(
            paths: paths, environment: ["LAI_CORE_BINARY": "/nonexistent/lai-core"], searchStart: start))
        #expect(command.executable.path == release.path)

        #expect(CoreLauncher.locate(paths: paths, environment: [:], searchStart: elsewhere) == nil)
    }
}
