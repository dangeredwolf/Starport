import Foundation
import Security
import StarportCore

nonisolated protocol SecretStore: Sendable {
    func secret(for purpose: SecretPurpose) async -> String?
    func store(_ secret: String, for purpose: SecretPurpose) async
}

/// Off the main thread throughout, because macOS may first ask the user to unlock the Keychain.
nonisolated struct Keychain: SecretStore {
    /// Shared with the iOS extensions.
    var group: String?
    // Recheck the preference for every operation, including in long-lived Files extensions.
    var passwordDestination: @Sendable () -> PasswordDestination? = { nil }

    struct PasswordDestination: Sendable {
        let group: String
        var synchronizable = true
    }

    static let passwordPreference = "SyncsPasswords"

    static var standard: Keychain {
        #if os(macOS)
        return Keychain(passwordDestination: {
            guard UserDefaults.standard.bool(forKey: passwordPreference),
                let container = Bundle.main.object(forInfoDictionaryKey: "StarportCloudContainer") as? String,
                !container.isEmpty, let applicationIdentifier
            else { return nil }
            return PasswordDestination(group: applicationIdentifier + ".passwords")
        })
        #else
        return Keychain(group: AppGroup.name, passwordDestination: {
            guard AppGroup.name != nil, AppGroup.defaults.bool(forKey: passwordPreference) else { return nil }
            guard let group = Bundle.main.object(forInfoDictionaryKey: "StarportPasswordGroup") as? String,
                !group.isEmpty else { return nil }
            return PasswordDestination(group: group)
        })
        #endif
    }

    // Only the app's own Internet passwords can sync. Key passphrases, sudo and
    // vault passwords are generic passwords and never enter the shared group.
    func syncedQuery(_ purpose: SecretPurpose) -> [CFString: Any]? {
        guard case .password(_, _, _, let scheme) = purpose, scheme != .nfs,
            let destination = passwordDestination() else { return nil }
        var attributes = Self.attributes(purpose)
        attributes[kSecAttrAccessGroup] = destination.group
        attributes[kSecAttrSynchronizable] = destination.synchronizable
        #if os(macOS)
        attributes[kSecUseDataProtectionKeychain] = true
        #endif
        return attributes
    }

    #if os(macOS)
    // A team signature alone isn't enough. Builds without a provisioned app identifier
    // (including ad hoc builds) must keep using the file-based login keychain.
    static let applicationIdentifier: String? = {
        guard let task = SecTaskCreateFromSelf(nil) else { return nil }
        return SecTaskCopyValueForEntitlement(task, "com.apple.application-identifier" as CFString, nil) as? String
    }()
    #endif

    private func query(_ purpose: SecretPurpose) -> [CFString: Any] {
        var query = Self.attributes(purpose)
        if let group { query[kSecAttrAccessGroup] = group }
        #if os(macOS)
        if let identifier = Self.applicationIdentifier {
            query[kSecUseDataProtectionKeychain] = true
            query[kSecAttrAccessGroup] = identifier
        }
        #endif
        return query
    }

    /// What tells one entry from the others.
    static func attributes(_ purpose: SecretPurpose) -> [CFString: Any] {
        switch purpose {
        case .password(let user, let host, let port, let scheme):
            var attributes: [CFString: Any] = [
                kSecClass: kSecClassInternetPassword,
                kSecAttrServer: host,
                kSecAttrPort: Int(port),
                kSecAttrAccount: user,
            ]
            // Entries for FTP without a domain are from when there was only one kind of them. Any could be
            // for an encrypted connection or for one that is not, so nothing finds them any more.
            switch scheme {
            case .sftp:
                attributes[kSecAttrProtocol] = kSecAttrProtocolSSH
            case .s3:
                attributes[kSecAttrProtocol] = kSecAttrProtocolHTTPS
                attributes[kSecAttrSecurityDomain] = "s3"
            case .s3Unencrypted:
                attributes[kSecAttrProtocol] = kSecAttrProtocolHTTP
                attributes[kSecAttrSecurityDomain] = "s3-unencrypted"
            case .smb:
                // Older entries could be for either, and are safe to use with encryption.
                attributes[kSecAttrProtocol] = kSecAttrProtocolSMB
            case .smbUnencrypted:
                // The password does not travel, but whoever records the login can try to guess it. There is
                // no protocol here, as those with encryption have no domain and would find this one too.
                attributes[kSecAttrSecurityDomain] = "smb-unencrypted"
            case .ftpTls:
                attributes[kSecAttrProtocol] = kSecAttrProtocolFTPS
                attributes[kSecAttrSecurityDomain] = "ftp-tls"
            case .ftpImplicitTls:
                attributes[kSecAttrProtocol] = kSecAttrProtocolFTPS
                attributes[kSecAttrSecurityDomain] = "ftp-implicit-tls"
            case .ftpUnencrypted:
                attributes[kSecAttrProtocol] = kSecAttrProtocolFTP
                attributes[kSecAttrSecurityDomain] = "ftp-unencrypted"
            case .nfs:
                // It has no passwords.
                attributes[kSecAttrSecurityDomain] = "nfs"
            case .webdav:
                attributes[kSecAttrProtocol] = kSecAttrProtocolHTTPS
                attributes[kSecAttrSecurityDomain] = "webdav"
            case .webdavUnencrypted:
                attributes[kSecAttrProtocol] = kSecAttrProtocolHTTP
                attributes[kSecAttrSecurityDomain] = "webdav-unencrypted"
            }
            return attributes
        case .sudo(let user, let host, let port):
            return [
                kSecClass: kSecClassGenericPassword,
                kSecAttrService: "Starport sudo \(host):\(port)",
                kSecAttrAccount: user,
            ]
        case .keyFile(let path):
            return [
                kSecClass: kSecClassGenericPassword,
                kSecAttrService: "Starport SSH key",
                kSecAttrAccount: path,
            ]
        case .heldKey(let id):
            return [
                kSecClass: kSecClassGenericPassword,
                kSecAttrService: "Starport SSH key passphrase",
                kSecAttrAccount: id,
            ]
        case .vault(let id):
            return [
                kSecClass: kSecClassGenericPassword,
                kSecAttrService: "Starport Cryptomator vault",
                kSecAttrAccount: id,
            ]
        }
    }

    /// Entries for S3 saved before WebDAV existed had no security domain. Only match items whose
    /// security domain is empty so WebDAV entries on the same host and port are never touched.
    /// They could be from encrypted connections, so unencrypted ones do not get them.
    private func legacyS3Refs(for purpose: SecretPurpose) -> [Data] {
        guard case .password(let user, let host, let port, let scheme) = purpose,
            scheme == .s3
        else { return [] }
        var query: [CFString: Any] = [
            kSecClass: kSecClassInternetPassword,
            kSecAttrServer: host,
            kSecAttrPort: Int(port),
            kSecAttrAccount: user,
            kSecAttrProtocol: kSecAttrProtocolHTTPS,
            kSecMatchLimit: kSecMatchLimitAll,
            kSecReturnAttributes: true,
            kSecReturnPersistentRef: true,
        ]
        if let group { query[kSecAttrAccessGroup] = group }
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
            let items = result as? [[CFString: Any]]
        else { return [] }
        return items.compactMap { item in
            let domain = item[kSecAttrSecurityDomain] as? String ?? ""
            guard domain.isEmpty else { return nil }
            return item[kSecValuePersistentRef] as? Data
        }
    }

    private func read(_ attributes: [CFString: Any]) -> (OSStatus, Data?) {
        var query = attributes
        query[kSecReturnData] = true
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        return (status, result as? Data)
    }

    @concurrent
    func secret(for purpose: SecretPurpose) async -> String? {
        guard let synced = syncedQuery(purpose) else { return localSecret(for: purpose) }
        let (status, data) = read(synced)
        if status == errSecSuccess, let data {
            // Keep a local copy for when the user turns off password sync.
            if read(query(purpose)).1 != data {
                saveLocal(data, for: purpose)
            }
            return String(decoding: data, as: UTF8.self)
        }
        let local = localSecret(for: purpose)
        if status == errSecItemNotFound, let local {
            // Includes older login keychain entries migrated on first use.
            publish(Data(local.utf8), for: purpose, replace: false)
        }
        return local
    }

    private func localSecret(for purpose: SecretPurpose) -> String? {
        let (status, data) = read(query(purpose))
        if status == errSecSuccess, let data { return String(decoding: data, as: UTF8.self) }
        guard status == errSecItemNotFound else { return nil }

        #if os(macOS)
        if Self.applicationIdentifier != nil {
            let (legacyStatus, legacy) = read(Self.attributes(purpose))
            if legacyStatus == errSecSuccess, let legacy {
                return migrate(legacy, for: purpose)
            }
            guard legacyStatus == errSecItemNotFound else { return nil }
        }
        #endif
        for ref in legacyS3Refs(for: purpose) {
            let lookup: [CFString: Any] = [kSecValuePersistentRef: ref, kSecReturnData: true]
            var data: CFTypeRef?
            if SecItemCopyMatching(lookup as CFDictionary, &data) == errSecSuccess,
                let data = data as? Data
            {
                #if os(macOS)
                if Self.applicationIdentifier != nil { return migrate(data, for: purpose) }
                #endif
                return String(decoding: data, as: UTF8.self)
            }
        }
        return nil
    }

    #if os(macOS)
    // Login keychain Internet passwords can belong to other apps. Copy without
    // deleting them, and never overwrite a newer password saved during the prompt.
    private func migrate(_ data: Data, for purpose: SecretPurpose) -> String? {
        let status = add(purpose, to: query(purpose), value: value(data, for: purpose))
        if status == errSecDuplicateItem {
            let (result, current) = read(query(purpose))
            guard result == errSecSuccess, let current else { return nil }
            return String(decoding: current, as: UTF8.self)
        }
        if status != errSecSuccess { NSLog("Cannot migrate to the Keychain: %d", status) }
        return String(decoding: data, as: UTF8.self)
    }
    #endif

    private func value(_ data: Data, for purpose: SecretPurpose) -> [CFString: Any] {
        var value: [CFString: Any] = [kSecValueData: data]
        #if os(macOS)
        if Self.applicationIdentifier != nil {
            // Background transfers may reconnect while the screen is locked.
            value[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        }
        #else
        if group != nil {
            value[kSecAttrAccessible] = switch purpose {
            // The key itself never leaves this device, so its passphrase has no business elsewhere either.
            case .heldKey: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            // Backups may have these, so that a new device knows them too.
            case .password, .sudo, .keyFile, .vault: kSecAttrAccessibleAfterFirstUnlock
            }
        }
        #endif
        return value
    }

    private func add(_ purpose: SecretPurpose, to query: [CFString: Any], value: [CFString: Any]) -> OSStatus {
        var attributes = query
        attributes.merge(value) { $1 }
        attributes[kSecAttrLabel] = switch purpose {
        case .password(_, let host, _, _): host
        case .keyFile(let path): "Starport: \((path as NSString).lastPathComponent)"
        case .sudo(_, let host, _): "Starport sudo on \(host)"
        case .heldKey: "Starport SSH key"
        case .vault: "Starport: Cryptomator vault"
        }
        return SecItemAdd(attributes as CFDictionary, nil)
    }

    @concurrent
    func store(_ secret: String, for purpose: SecretPurpose) async {
        let data = Data(secret.utf8)
        saveLocal(data, for: purpose)
        publish(data, for: purpose, replace: true)
    }

    private func write(_ purpose: SecretPurpose, to attributes: [CFString: Any], value: [CFString: Any]) -> OSStatus {
        var status = SecItemUpdate(attributes as CFDictionary, value as CFDictionary)
        if status == errSecItemNotFound {
            status = add(purpose, to: attributes, value: value)
            if status == errSecDuplicateItem {
                status = SecItemUpdate(attributes as CFDictionary, value as CFDictionary)
            }
        }
        return status
    }

    private func publish(_ data: Data, for purpose: SecretPurpose, replace: Bool) {
        guard let synced = syncedQuery(purpose) else { return }
        let value: [CFString: Any] = [kSecValueData: data, kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlock]
        let status = replace ? write(purpose, to: synced, value: value) : add(purpose, to: synced, value: value)
        if status != errSecSuccess && (replace || status != errSecDuplicateItem) {
            NSLog("Cannot save to iCloud Keychain: %d", status)
        }
    }

    private func saveLocal(_ data: Data, for purpose: SecretPurpose) {
        let status = write(purpose, to: query(purpose), value: value(data, for: purpose))
        if status == errSecSuccess {
            #if os(macOS)
            if Self.applicationIdentifier != nil { return }
            #endif
            for ref in legacyS3Refs(for: purpose) {
                SecItemDelete([kSecValuePersistentRef: ref] as CFDictionary)
            }
        } else {
            NSLog("Cannot save to the Keychain: %d", status)
        }
    }

    // Seed iCloud Keychain without opening the Mac's shared login keychain or
    // overwriting a password already saved on another device.
    @concurrent
    func publishExistingPasswords() async {
        guard passwordDestination() != nil else { return }
        #if os(macOS)
        guard let localGroup = Self.applicationIdentifier else { return }
        #else
        guard let localGroup = group else { return }
        #endif
        var search: [CFString: Any] = [
            kSecClass: kSecClassInternetPassword, kSecAttrAccessGroup: localGroup,
            kSecAttrSynchronizable: false, kSecReturnAttributes: true, kSecMatchLimit: kSecMatchLimitAll,
        ]
        #if os(macOS)
        search[kSecUseDataProtectionKeychain] = true
        #endif
        var result: CFTypeRef?
        let status = SecItemCopyMatching(search as CFDictionary, &result)
        guard status == errSecSuccess, let items = result as? [[CFString: Any]] else {
            if status != errSecItemNotFound { NSLog("Cannot list saved passwords: %d", status) }
            return
        }
        for item in items {
            guard passwordDestination() != nil, !Task.isCancelled else { return }
            guard let purpose = Self.passwordPurpose(item), let data = read(query(purpose)).1 else { continue }
            publish(data, for: purpose, replace: false)
        }
    }

    static func passwordPurpose(_ item: [CFString: Any]) -> SecretPurpose? {
        guard let host = item[kSecAttrServer] as? String, let user = item[kSecAttrAccount] as? String,
            let number = item[kSecAttrPort] as? NSNumber, let port = UInt16(exactly: number) else { return nil }
        let schemes: [Scheme] = [
            .sftp, .s3, .s3Unencrypted, .smb, .smbUnencrypted, .ftpTls, .ftpImplicitTls, .ftpUnencrypted,
            .webdav, .webdavUnencrypted,
        ]
        for scheme in schemes {
            let purpose = SecretPurpose.password(user: user, host: host, port: port, scheme: scheme)
            let attributes = attributes(purpose)
            if [kSecAttrProtocol, kSecAttrSecurityDomain].allSatisfy({
                (attributes[$0] as? String ?? "") == (item[$0] as? String ?? "")
            }) { return purpose }
        }
        return nil
    }

    func remove(_ purpose: SecretPurpose) {
        if let synced = syncedQuery(purpose) {
            let status = SecItemDelete(synced as CFDictionary)
            if status != errSecSuccess && status != errSecItemNotFound {
                NSLog("Cannot remove from iCloud Keychain: %d", status)
            }
        }
        #if os(macOS)
        if Self.applicationIdentifier != nil {
            // Otherwise the next lookup could import the old password again.
            SecItemDelete(Self.attributes(purpose) as CFDictionary)
        }
        #endif
        let status = SecItemDelete(query(purpose) as CFDictionary)
        if status != errSecSuccess && status != errSecItemNotFound {
            NSLog("Cannot remove from the Keychain: %d", status)
        }
        for ref in legacyS3Refs(for: purpose) {
            SecItemDelete([kSecValuePersistentRef: ref] as CFDictionary)
        }
    }
}

/// Certificates the user chose to trust although the system does not.
final class TrustedCertificates {
    private var fingerprints: [String: Set<String>] = [:]
    private var file: StoredFile

    init(folder: URL) {
        file = StoredFile(folder.appending(path: "Certificates.json"))
        fingerprints = file.load([String: Set<String>].self) ?? [:]
    }

    func contains(_ fingerprint: String, for host: String) -> Bool {
        fingerprints[host]?.contains(fingerprint) ?? false
    }

    func trust(_ fingerprint: String, for host: String) {
        fingerprints[host, default: []].insert(fingerprint)
        do {
            try file.save(fingerprints)
        } catch {
            NSLog("Cannot save %@: %@", file.url.path, "\(error)")
        }
    }
}
