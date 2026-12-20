import Foundation
import Security

// Keychain operations for the Account Hub (Phase 6). The core keeps OAuth refresh tokens only
// here: generic passwords, this device only, never synchronised. The helper refuses any service
// outside `keychainServicePrefix`, so a bug in the core cannot reach other apps' items.
// Secrets are never logged.

/// Every service this helper may touch starts with this (`<prefix><account uuid>`).
public let keychainServicePrefix = "com.localaiassistant.accounts."

/// Where secrets go (the system Keychain in the app; a dictionary in tests).
public protocol SecretVault: Sendable {
    func set(service: String, account: String, secret: String) throws
    func get(service: String, account: String) throws -> String?
    /// Delete every item of `service`; returns how many there were.
    func deleteService(_ service: String) throws -> Int
}

/// Service and account names the helper accepts.
public enum KeychainNames {
    public static func checkService(_ service: String) throws {
        guard service.hasPrefix(keychainServicePrefix) else {
            throw HelperError("permission_denied", "not an assistant Keychain item")
        }
        let rest = service.dropFirst(keychainServicePrefix.count)
        guard !rest.isEmpty, rest.count <= 128,
              rest.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == ".") })
        else {
            throw HelperError("permission_denied", "not an assistant Keychain item")
        }
    }

    public static func checkAccount(_ account: String) throws {
        guard !account.isEmpty, account.count <= 64,
              account.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_" || $0 == "-") })
        else {
            throw HelperError("invalid", "not a valid Keychain item name")
        }
    }
}

/// The macOS Keychain (Security framework). Uses the data protection keychain when the helper is
/// signed with a keychain access group; otherwise the login keychain, where the item's access
/// list trusts only this helper executable (other apps must ask the user).
///
/// Because the helper's signing/entitlement state may change between builds, `get` and `delete`
/// look in **both** keychains (an item written before the entitlement existed lives in the login
/// keychain and would otherwise read as "no item"); `set` keeps using the data protection keychain
/// when entitled and the login keychain otherwise.
public final class SystemKeychain: SecretVault {
    public init() {}

    private func base(_ service: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrSynchronizable as String: false,
        ]
    }

    /// Run with the data protection keychain first; fall back to the file keychain when the
    /// executable lacks the entitlement for it.
    private func withKeychain(_ body: ([String: Any]) -> OSStatus) -> OSStatus {
        let status = body([kSecUseDataProtectionKeychain as String: true])
        if status == errSecMissingEntitlement {
            return body([:])
        }
        return status
    }

    private func check(_ status: OSStatus, _ what: String) throws {
        guard status == errSecSuccess else {
            let message = (SecCopyErrorMessageString(status, nil) as String?) ?? "OSStatus \(status)"
            throw HelperError(status == errSecInteractionNotAllowed ? "permission_denied" : "error",
                              "Keychain \(what) failed: \(message)")
        }
    }

    public func set(service: String, account: String, secret: String) throws {
        let data = Data(secret.utf8)
        let status = withKeychain { extra in
            var query = base(service).merging(extra) { a, _ in a }
            query[kSecAttrAccount as String] = account
            let update: [String: Any] = [kSecValueData as String: data]
            let updated = SecItemUpdate(query as CFDictionary, update as CFDictionary)
            if updated != errSecItemNotFound { return updated }
            query[kSecValueData as String] = data
            if !extra.isEmpty {
                // Data protection keychain: only while unlocked, never leaves this Mac.
                query[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            }
            query[kSecAttrLabel as String] = "Local AI Assistant account"
            return SecItemAdd(query as CFDictionary, nil)
        }
        try check(status, "write")
    }

    public func get(service: String, account: String) throws -> String? {
        // Both keychains are searched: first the data protection keychain, then the login keychain.
        for extra in [[kSecUseDataProtectionKeychain as String: true], [:]] as [[String: Any]] {
            var found: CFTypeRef?
            var query = base(service).merging(extra) { a, _ in a }
            query[kSecAttrAccount as String] = account
            query[kSecReturnData as String] = true
            query[kSecMatchLimit as String] = kSecMatchLimitOne
            let status = SecItemCopyMatching(query as CFDictionary, &found)
            if status == errSecItemNotFound || status == errSecMissingEntitlement { continue }
            try check(status, "read")
            guard let data = found as? Data else { return nil }
            return String(data: data, encoding: .utf8)
        }
        return nil
    }

    public func deleteService(_ service: String) throws -> Int {
        var deleted = 0
        for extra in [[kSecUseDataProtectionKeychain as String: true], [:]] as [[String: Any]] {
            var query = base(service).merging(extra) { a, _ in a }
            query[kSecReturnAttributes as String] = true
            query[kSecMatchLimit as String] = kSecMatchLimitAll
            var found: CFTypeRef?
            let listed = SecItemCopyMatching(query as CFDictionary, &found)
            if listed == errSecMissingEntitlement || listed == errSecItemNotFound { continue }
            try check(listed, "lookup")
            let count = (found as? [[String: Any]])?.count ?? 0
            let removal = base(service).merging(extra) { a, _ in a }
            let status = SecItemDelete(removal as CFDictionary)
            if status == errSecItemNotFound { continue }
            try check(status, "delete")
            deleted += count
        }
        return deleted
    }
}

/// In-memory vault (tests and previews).
public final class MemoryVault: SecretVault, @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String: [String: String]] = [:]
    public init() {}
    public func set(service: String, account: String, secret: String) throws {
        lock.withLock { items[service, default: [:]][account] = secret }
    }
    public func get(service: String, account: String) throws -> String? {
        lock.withLock { items[service]?[account] }
    }
    public func deleteService(_ service: String) throws -> Int {
        lock.withLock { items.removeValue(forKey: service)?.count ?? 0 }
    }
}
