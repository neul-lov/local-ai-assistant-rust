import Foundation
import Testing
@testable import LAINativeHelperKit

// The helper's Keychain operations (Phase 6): only the assistant's own services, per-account
// isolation, deletion by service, and a real round trip through the macOS Keychain.

@Suite("Keychain operations")
struct KeychainTests {
    let serviceA = keychainServicePrefix + "11111111-1111-4111-8111-111111111111"
    let serviceB = keychainServicePrefix + "22222222-2222-4222-8222-222222222222"

    func call(_ server: HelperServer, _ json: String) async throws -> [String: Any] {
        let reply = try #require(await server.respond(to: Data(json.utf8)))
        return try #require(try JSONSerialization.jsonObject(with: reply.0) as? [String: Any])
    }

    @Test func foreignServicesAreRefused() async throws {
        let vault = MemoryVault()
        let server = HelperServer(keychain: vault)
        for service in ["com.apple.account.Google", keychainServicePrefix, keychainServicePrefix + "a/../b", "login"] {
            let reply = try await call(server, #"{"id":1,"op":"keychain_get","args":{"service":"\#(service)","account":"refresh_token"}}"#)
            #expect(reply["ok"] as? Bool == false, "\(service)")
            #expect((reply["error"] as? [String: Any])?["code"] as? String == "permission_denied")
        }
        let reply = try await call(server, #"{"id":2,"op":"keychain_delete","args":{"service":"com.apple.account.Google"}}"#)
        #expect(reply["ok"] as? Bool == false)
    }

    @Test func itemsAreKeptPerAccount() async throws {
        let vault = MemoryVault()
        let server = HelperServer(keychain: vault)
        _ = try await call(server, #"{"id":1,"op":"keychain_set","args":{"service":"\#(serviceA)","account":"refresh_token","secret":"1//a"}}"#)
        _ = try await call(server, #"{"id":2,"op":"keychain_set","args":{"service":"\#(serviceB)","account":"refresh_token","secret":"1//b"}}"#)
        let a = try await call(server, #"{"id":3,"op":"keychain_get","args":{"service":"\#(serviceA)","account":"refresh_token"}}"#)
        #expect((a["result"] as? [String: Any])?["secret"] as? String == "1//a")
        let deleted = try await call(server, #"{"id":4,"op":"keychain_delete","args":{"service":"\#(serviceA)"}}"#)
        #expect((deleted["result"] as? [String: Any])?["deleted"] as? Int == 1)
        let gone = try await call(server, #"{"id":5,"op":"keychain_get","args":{"service":"\#(serviceA)","account":"refresh_token"}}"#)
        // No item: the reply has no "secret" key at all.
        #expect((gone["result"] as? [String: Any])?.isEmpty == true)
        let b = try await call(server, #"{"id":6,"op":"keychain_get","args":{"service":"\#(serviceB)","account":"refresh_token"}}"#)
        #expect((b["result"] as? [String: Any])?["secret"] as? String == "1//b")
        let empty = try await call(server, #"{"id":7,"op":"keychain_set","args":{"service":"\#(serviceA)","account":"refresh_token","secret":""}}"#)
        #expect(empty["ok"] as? Bool == false)
    }

    @Test func systemKeychainRoundTrip() throws {
        let keychain = SystemKeychain()
        let service = keychainServicePrefix + "test-" + UUID().uuidString.lowercased()
        let other = keychainServicePrefix + "test-" + UUID().uuidString.lowercased()
        defer {
            _ = try? keychain.deleteService(service)
            _ = try? keychain.deleteService(other)
        }
        #expect(try keychain.get(service: service, account: "refresh_token") == nil)
        try keychain.set(service: service, account: "refresh_token", secret: "1//first")
        try keychain.set(service: service, account: "refresh_token", secret: "1//second") // update
        try keychain.set(service: other, account: "refresh_token", secret: "1//other")
        #expect(try keychain.get(service: service, account: "refresh_token") == "1//second")
        #expect(try keychain.deleteService(service) == 1)
        #expect(try keychain.get(service: service, account: "refresh_token") == nil)
        #expect(try keychain.get(service: other, account: "refresh_token") == "1//other")
    }
}
