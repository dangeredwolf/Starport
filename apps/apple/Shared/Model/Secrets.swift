import Foundation
import Security
import StarportCore

nonisolated protocol SecretStore: Sendable {
    func secret(for purpose: SecretPurpose) async -> String?
    func store(_ secret: String, for purpose: SecretPurpose) async
}

/// Off the main thread throughout, because macOS may first ask the user to unlock the Keychain.
nonisolated struct Keychain: SecretStore {
    /// Shared with whoever else belongs to this group. Mac apps without a sandbox have no need of it.
    var group: String?

    private func query(_ purpose: SecretPurpose) -> [CFString: Any] {
        var query = Self.attributes(purpose)
        if let group { query[kSecAttrAccessGroup] = group }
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

    @concurrent
    func secret(for purpose: SecretPurpose) async -> String? {
        var query = query(purpose)
        query[kSecReturnData] = true
        var result: CFTypeRef?
        if SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess {
            return (result as? Data).map { String(decoding: $0, as: UTF8.self) }
        }
        for ref in legacyS3Refs(for: purpose) {
            let lookup: [CFString: Any] = [kSecValuePersistentRef: ref, kSecReturnData: true]
            var data: CFTypeRef?
            if SecItemCopyMatching(lookup as CFDictionary, &data) == errSecSuccess,
                let data = data as? Data
            {
                return String(decoding: data, as: UTF8.self)
            }
        }
        return nil
    }

    @concurrent
    func store(_ secret: String, for purpose: SecretPurpose) async {
        var attributes = query(purpose)
        var value: [CFString: Any] = [kSecValueData: Data(secret.utf8)]
        // Servers are also needed while the screen is locked, by whatever goes on in the background.
        if group != nil {
            value[kSecAttrAccessible] = switch purpose {
            // The key itself never leaves this device, so its passphrase has no business elsewhere either.
            case .heldKey: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            // Backups may have these, so that a new device knows them too.
            case .password, .sudo, .keyFile, .vault: kSecAttrAccessibleAfterFirstUnlock
            }
        }
        var status = SecItemUpdate(attributes as CFDictionary, value as CFDictionary)
        if status == errSecItemNotFound {
            attributes.merge(value) { $1 }
            attributes[kSecAttrLabel] = switch purpose {
            case .password(_, let host, _, _): host
            case .keyFile(let path): "Starport: \((path as NSString).lastPathComponent)"
            case .sudo(_, let host, _): "Starport sudo on \(host)"
            case .heldKey: "Starport SSH key"
            case .vault: "Starport: Cryptomator vault"
            }
            status = SecItemAdd(attributes as CFDictionary, nil)
        }
        if status == errSecSuccess {
            for ref in legacyS3Refs(for: purpose) {
                SecItemDelete([kSecValuePersistentRef: ref] as CFDictionary)
            }
        } else {
            NSLog("Cannot save to the Keychain: %d", status)
        }
    }

    func remove(_ purpose: SecretPurpose) {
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
