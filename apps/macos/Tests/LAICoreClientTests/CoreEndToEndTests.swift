import Darwin
import Foundation
import Testing
@testable import LAICoreClient

/// Launches the real Rust Agent Core (`core/target/{release,debug}/lai-core`) and talks to it over
/// the authenticated Unix socket. Skipped (with a recorded reason) only if the binary is not built.
@Suite("End-to-end against the Rust core", .serialized)
struct CoreEndToEndTests {
    final class RunningCore {
        let base: URL
        let paths: CorePaths
        let launcher = CoreLauncher()

        init() async throws {
            base = try makeShortTempDir()
            paths = CorePaths(baseDir: base.appendingPathComponent("b"))
            let command = CoreLauncher.Command(
                executable: Repo.coreBinary,
                arguments: ["serve", "--base-dir", paths.baseDir.path]
            )
            try launcher.launch(command)
            try await launcher.waitUntilReady(paths: paths, timeout: 30)
        }

        func stop() {
            launcher.terminate()
            try? FileManager.default.removeItem(at: base)
        }
    }

    @Test(.enabled(if: Repo.coreAvailable, "lai-core not built (cd core && cargo build --release)"))
    func handshakePingHealthBackupCancel() async throws {
        let core = try await RunningCore()
        defer { core.stop() }

        let client = try await CoreClient.connect(paths: core.paths, clientName: "swift-tests")
        defer { client.close() }
        #expect(client.session.protocolVersion == WireProtocol.version)
        #expect(client.session.maxFrameBytes > 0)

        let pong = try await client.ping(nonce: "swift-1", timeoutMs: 5000)
        #expect(pong.nonce == "swift-1")
        #expect(abs(pong.serverTime.timeIntervalSinceNow) < 60)

        let health = try await client.health()
        #expect(health.status == .ok)
        #expect(Set(health.components.map(\.name)) == [
            "instance_lock", "database", "audit_marker", "settings", "resource_governor", "model_runtime", "browser", "logins", "ui_notifications",
            "keychain", "accounts", "screen", "automation", "scheduler", "ipc_server",
        ])
        #expect(health.components.allSatisfy { $0.healthy && $0.state == .running })

        let backup = try await client.backup()
        #expect(backup.sizeBytes > 0)
        #expect(FileManager.default.fileExists(atPath: backup.backupFile))

        let ack = try await client.cancel(requestID: UUID())
        #expect(ack.cancelled == false)

        // Concurrent requests are multiplexed by request_id.
        let nonces = (0..<20).map { "n\($0)" }
        let results = try await withThrowingTaskGroup(of: String?.self) { group in
            for nonce in nonces { group.addTask { try await client.ping(nonce: nonce).nonce } }
            return try await group.reduce(into: [String?]()) { $0.append($1) }
        }
        #expect(Set(results.compactMap { $0 }) == Set(nonces))
    }

    @Test(.enabled(if: Repo.coreAvailable, "lai-core not built (cd core && cargo build --release)"))
    func timeoutAboveServerMaximumIsAStructuredError() async throws {
        let core = try await RunningCore()
        defer { core.stop() }
        let client = try await CoreClient.connect(paths: core.paths)
        defer { client.close() }
        let reply = try await client.send(.ping(PingPayload()), timeoutMs: client.session.maxTimeoutMs + 1)
        guard case .error(let error) = reply.body else { Issue.record("expected error, got \(reply.body.type)"); return }
        #expect(error.code == .validationFailed)
        // Connection stays usable after a rejected request.
        _ = try await client.ping()
    }

    @Test(.enabled(if: Repo.coreAvailable, "lai-core not built (cd core && cargo build --release)"))
    func wrongTokenIsRejected() async throws {
        let core = try await RunningCore()
        defer { core.stop() }
        let wrong = String(repeating: "x", count: 43)
        do {
            _ = try await CoreClient.connect(socketPath: core.paths.socketURL.path, token: wrong)
            Issue.record("handshake with a wrong token succeeded")
        } catch let CoreClientError.remote(payload) {
            #expect(payload.code == .authFailed)
        }
        // A correct client can still connect afterwards.
        let client = try await CoreClient.connect(paths: core.paths)
        _ = try await client.ping()
        client.close()
    }

    @Test(.enabled(if: Repo.coreAvailable, "lai-core not built (cd core && cargo build --release)"))
    func sigtermShutsDownGracefullyAndClientSeesDisconnect() async throws {
        let core = try await RunningCore()
        let client = try await CoreClient.connect(paths: core.paths)
        let disconnected = AsyncStream<String>.makeStream()
        client.onDisconnect { error in
            disconnected.continuation.yield(String(describing: error))
            disconnected.continuation.finish()
        }
        _ = try await client.ping()
        core.launcher.terminate()

        var iterator = disconnected.stream.makeAsyncIterator()
        let reason = await iterator.next()
        #expect(reason != nil)
        #expect(client.isConnected == false)
        #expect(!FileManager.default.fileExists(atPath: core.paths.socketURL.path))
        #expect(!FileManager.default.fileExists(atPath: core.paths.tokenURL.path))
        await #expect(throws: (any Error).self) { _ = try await client.ping() }
        core.stop()
    }
}
