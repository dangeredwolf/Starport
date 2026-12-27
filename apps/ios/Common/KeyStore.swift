import Foundation
import Security
import StarportCore

nonisolated struct PrivateKey: Codable, Hashable, Identifiable, Sendable {
    var id = UUID()
    /// Unique, shown to the user in key lists and prompts.
    var name: String
    /// In OpenSSH's format, or another one that the core can read. May be locked with a passphrase.
    let text: String
    var created = Date.now
}

nonisolated protocol KeyStorage: Sendable {
    func load() -> [PrivateKey]
    func save(_ key: PrivateKey) throws
    func remove(_ id: UUID) throws
}

/// The keys to log in to SSH servers with. There is no `~/.ssh` here to find them in.
final class KeyStore {
    static let didChange = Notification.Name("KeyStoreDidChange")

    /// Always up to date, also for whoever is already using it.
    let ring = SshKeys()
    private(set) var keys: [PrivateKey] = []
    private let storage: any KeyStorage

    init(storage: any KeyStorage) {
        self.storage = storage
        show(storage.load())
    }

    private func show(_ keys: [PrivateKey]) {
        self.keys = keys.sorted { $0.created < $1.created }
        ring.replace(keys: self.keys.map { SshKey(id: $0.id.uuidString, name: $0.name, text: $0.text) })
        NotificationCenter.default.post(name: Self.didChange, object: self)
    }

    func generate(name: String, kind: SshKeyKind = .ed25519) throws -> PrivateKey {
        let name = freeName(name)
        return try keep(PrivateKey(name: name, text: generateSshKey(comment: name, kind: kind)))
    }

    /// Adds a key from elsewhere. Fails if it is not one.
    func add(_ text: String, name: String) throws -> PrivateKey {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines) + "\n"
        if let known = keys.first(where: { $0.text == text }) { return known }
        _ = try describeSshKey(text: text)
        return try keep(PrivateKey(name: freeName(name), text: text))
    }

    func rename(_ key: PrivateKey, to name: String) throws {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, name != key.name else { return }
        var renamed = key
        renamed.name = freeName(name, for: key)
        _ = try keep(renamed)
    }

    func remove(_ key: PrivateKey) throws {
        try storage.remove(key.id)
        show(keys.filter { $0.id != key.id })
    }

    private func keep(_ key: PrivateKey) throws -> PrivateKey {
        try storage.save(key)
        show(keys.filter { $0.id != key.id } + [key])
        return key
    }

    private func freeName(_ wanted: String, for key: PrivateKey? = nil) -> String {
        let taken = Set(keys.filter { $0.id != key?.id }.map(\.name))
        let name = wanted.trimmingCharacters(in: .whitespacesAndNewlines)
        let base = name.isEmpty ? String(localized: "SSH Key") : name
        return taken.contains(base)
            ? (2...).lazy.map { "\(base) \($0)" }.first { !taken.contains($0) }! : base
    }
}

/// Never leaves this device, not even in a backup.
nonisolated struct KeychainKeys: KeyStorage {
    var group: String?

    struct Failure: LocalizedError {
        let status: OSStatus
        var errorDescription: String? {
            let reason = SecCopyErrorMessageString(status, nil) as String?
                ?? String(localized: "error \(String(status))", comment: "A code of the system")
            return String(localized: "The Keychain did not accept this: \(reason)")
        }
    }

    private var query: [CFString: Any] {
        var query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: "Starport private SSH key",
        ]
        if let group { query[kSecAttrAccessGroup] = group }
        return query
    }

    func load() -> [PrivateKey] {
        var query = query
        query[kSecMatchLimit] = kSecMatchLimitAll
        query[kSecReturnAttributes] = true
        query[kSecReturnData] = true
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess else {
            if status != errSecItemNotFound { NSLog("Cannot read SSH keys from the Keychain: %d", status) }
            return []
        }
        let found = result as? [[CFString: Any]] ?? []
        return found.compactMap { item in
            do {
                return try JSONDecoder().decode(PrivateKey.self, from: item[kSecValueData] as? Data ?? Data())
            } catch {
                NSLog("Cannot make sense of an SSH key in the Keychain: %@", "\(error)")
                return nil
            }
        }
    }

    func save(_ key: PrivateKey) throws {
        var item = query
        item[kSecAttrAccount] = key.id.uuidString
        let value: [CFString: Any] = [
            kSecValueData: try JSONEncoder().encode(key), kSecAttrLabel: "Starport: \(key.name)",
        ]
        var status = SecItemUpdate(item as CFDictionary, value as CFDictionary)
        if status == errSecItemNotFound {
            item.merge(value) { $1 }
            // The Files app may need it while the screen is locked.
            item[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            status = SecItemAdd(item as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw Failure(status: status) }
    }

    func remove(_ id: UUID) throws {
        var item = query
        item[kSecAttrAccount] = id.uuidString
        let status = SecItemDelete(item as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else { throw Failure(status: status) }
        Keychain(group: group).remove(.heldKey(id: id.uuidString))
    }
}
