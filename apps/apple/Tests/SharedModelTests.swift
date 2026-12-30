import Foundation
import LocalAuthentication
import Security
import StarportCore
import Testing

@testable import Starport

/// As the core would say it.
nonisolated func entry(
    _ name: String, _ kind: EntryKind = .file, size: UInt64? = nil, modified: Date? = nil, mode: UInt32? = nil
) -> Entry {
    Entry(
        name: Data(name.utf8), text: name, extension: (name as NSString).pathExtension.lowercased(), kind: kind,
        size: size, modified: modified, mode: mode, permissions: nil)
}

/// What every app is tested with, see `tests` at the top of the repository.
nonisolated func sharedCases<Case: Decodable>(
    _ type: [Case].Type, from name: String, source: String = #filePath
) throws -> [Case] {
    let root = URL(filePath: source).appending(path: "../../../..").standardized
    return try JSONDecoder().decode(type, from: Data(contentsOf: root.appending(path: "tests/\(name)")))
}

struct ObserverTests {
    private static let name = Notification.Name("ObserverTests")

    @Test func whatIsPostedOnTheMainThreadArrivesRightAway() {
        let (observers, object) = (Observers(), NSObject())
        var count = 0
        observers.observe(Self.name, from: object) { _ in count += 1 }
        withExtendedLifetime(observers) { NotificationCenter.default.post(name: Self.name, object: object) }
        #expect(count == 1)
    }

    /// As the system does it with `NSFileProviderPendingSetDidChange`.
    @Test func whatIsPostedElsewhereArrivesOnTheMainThread() async {
        let observers = Observers()
        let wasOnMain = await withCheckedContinuation { continuation in
            observers.observe(Self.name) { notification in
                guard notification.userInfo?["elsewhere"] != nil else { return }
                continuation.resume(returning: Thread.isMainThread)
            }
            DispatchQueue.global().async {
                NotificationCenter.default.post(name: Self.name, object: nil, userInfo: ["elsewhere": true])
            }
        }
        // Without this, they could go away before anything is posted.
        withExtendedLifetime(observers) {}
        #expect(wasOnMain)
    }
}

struct SecretTests {
    #if os(macOS)
    @Test func loginKeychainPasswordsMigrateOnFirstRead() async throws {
        let keychain = Keychain()
        let id = UUID().uuidString
        let purposes: [SecretPurpose] = [
            .password(user: "me", host: "starport-\(id).invalid", port: 22, scheme: .sftp),
            .vault(id: id),
        ]
        for purpose in purposes {
            let legacy = Keychain.attributes(purpose)
            var item = legacy
            item[kSecValueData] = Data("original".utf8)
            item[kSecReturnPersistentRef] = true
            var ref: CFTypeRef?
            try #require(SecItemAdd(item as CFDictionary, &ref) == errSecSuccess)
            defer { keychain.remove(purpose) }
            #expect(await keychain.secret(for: purpose) == "original")

            if let identifier = Keychain.applicationIdentifier {
                var protected = legacy
                protected[kSecUseDataProtectionKeychain] = true
                protected[kSecAttrAccessGroup] = identifier
                protected[kSecReturnAttributes] = true
                var result: CFTypeRef?
                try #require(SecItemCopyMatching(protected as CFDictionary, &result) == errSecSuccess)
                let attributes = try #require(result as? [CFString: Any])
                let accessibility = attributes[kSecAttrAccessible] as? String
                #expect(accessibility == kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)
                // A change in the login keychain must no longer affect Starport.
                let changed = [kSecValueData: Data("changed".utf8)]
                let original = [kSecValuePersistentRef: try #require(ref as? Data)]
                #expect(SecItemUpdate(original as CFDictionary, changed as CFDictionary) == errSecSuccess)
                #expect(await keychain.secret(for: purpose) == "original")
            }
            await keychain.store("updated", for: purpose)
            #expect(await keychain.secret(for: purpose) == "updated")
            keychain.remove(purpose)
            #expect(await keychain.secret(for: purpose) == nil)
        }
    }
    #endif

    @Test func passwordSyncIsOptInAndLimitedToServerPasswords() throws {
        let enabled = Keychain(passwordDestination: { .init(group: "test.passwords") })
        let localOnly: [SecretPurpose] = [
            .sudo(user: "me", host: "example.com", port: 22), .keyFile(path: "/key"),
            .heldKey(id: "key"), .vault(id: "vault"),
            .password(user: "me", host: "example.com", port: 2049, scheme: .nfs),
        ]
        for purpose in localOnly {
            #expect(enabled.syncedQuery(purpose) == nil)
        }
        let schemes: [Scheme] = [
            .sftp, .ftpTls, .ftpImplicitTls, .ftpUnencrypted, .s3, .s3Unencrypted,
            .smb, .smbUnencrypted, .webdav, .webdavUnencrypted,
        ]
        for scheme in schemes {
            let purpose = SecretPurpose.password(user: "me", host: "example.com", port: 65535, scheme: scheme)
            #expect(Keychain().syncedQuery(purpose) == nil)
            let query = try #require(enabled.syncedQuery(purpose))
            #expect(query[kSecAttrSynchronizable] as? Bool == true)
            #expect(query[kSecAttrAccessGroup] as? String == "test.passwords")
            #expect(Keychain.passwordPurpose(Keychain.attributes(purpose)) == purpose)
        }
    }

    #if os(macOS)
    @Test func passwordSyncKeepsALocalCopyAndRespectsOptOut() async throws {
        guard CloudSync.container != nil, let identifier = Keychain.applicationIdentifier else { return }
        // Exercise both groups without sending test credentials to the user's iCloud account.
        let enabled = Keychain(passwordDestination: {
            .init(group: identifier + ".passwords", synchronizable: false)
        })
        let local = Keychain()
        let purpose = SecretPurpose.password(user: "me", host: "test-\(UUID()).invalid", port: 443, scheme: .s3)
        defer { enabled.remove(purpose) }
        await local.store("existing", for: purpose)
        #expect(await enabled.secret(for: purpose) == "existing")
        var remote = try #require(enabled.syncedQuery(purpose))
        remote[kSecReturnAttributes] = true
        var result: CFTypeRef?
        try #require(SecItemCopyMatching(remote as CFDictionary, &result) == errSecSuccess)
        let item = try #require(result as? [CFString: Any])
        #expect(Keychain.passwordPurpose(item) == purpose)
        #expect(item[kSecAttrAccessible] as? String == kSecAttrAccessibleAfterFirstUnlock as String)
        await enabled.store("updated", for: purpose)
        await local.store("offline", for: purpose)
        #expect(await local.secret(for: purpose) == "offline")
        #expect(await enabled.secret(for: purpose) == "updated")
        #expect(await local.secret(for: purpose) == "updated")
    }

    @Test func provisionedMacCanQueryThePasswordGroup() throws {
        guard CloudSync.container != nil, let identifier = Keychain.applicationIdentifier else { return }
        let keychain = Keychain(passwordDestination: { .init(group: identifier + ".passwords") })
        let purpose = SecretPurpose.password(user: "me", host: "test-\(UUID()).invalid", port: 443, scheme: .s3)
        let query = try #require(keychain.syncedQuery(purpose))
        #expect(SecItemCopyMatching(query as CFDictionary, nil) == errSecItemNotFound)
    }
    #endif

    @Test func everyKindOfFTPHasPasswordsOfItsOwn() {
        func attributes(_ scheme: Scheme) -> NSDictionary {
            Keychain.attributes(.password(user: "me", host: "example.com", port: 21, scheme: scheme)) as NSDictionary
        }
        let all: [Scheme] = [.ftpTls, .ftpImplicitTls, .ftpUnencrypted]
        #expect(Set(all.map(attributes)).count == 3)
        // Without this, they would also find what was saved when it did not say.
        #expect(all.allSatisfy { attributes($0)[kSecAttrSecurityDomain] != nil })
        #expect(attributes(.ftpUnencrypted)[kSecAttrProtocol] as? String == kSecAttrProtocolFTP as String)
        #expect(attributes(.ftpTls)[kSecAttrProtocol] as? String == kSecAttrProtocolFTPS as String)
        // These are found where they have always been.
        let ssh = [
            kSecClass: kSecClassInternetPassword, kSecAttrServer: "example.com", kSecAttrPort: 21,
            kSecAttrAccount: "me", kSecAttrProtocol: kSecAttrProtocolSSH,
        ] as [CFString: Any]
        #expect(attributes(.sftp) == ssh as NSDictionary)
        var smb = ssh
        smb[kSecAttrProtocol] = kSecAttrProtocolSMB
        #expect(attributes(.smb) == smb as NSDictionary)
        // The password may travel in the clear, and must not be mistaken for the secret key of S3.
        #expect(Set([Scheme.webdav, .webdavUnencrypted, .s3].map(attributes)).count == 3)
        #expect(attributes(.webdav)[kSecAttrSecurityDomain] != nil)
        #expect(attributes(.s3)[kSecAttrSecurityDomain] != nil)
        // No query may be a subset of another, or SecItemCopyMatching / SecItemUpdate would match both.
        let distinct: [Scheme] = [
            .sftp, .ftpTls, .ftpImplicitTls, .ftpUnencrypted, .s3, .s3Unencrypted, .smb, .smbUnencrypted, .nfs,
            .webdav, .webdavUnencrypted,
        ]
        for a in distinct {
            let qa = Keychain.attributes(.password(user: "me", host: "example.com", port: 443, scheme: a))
            for b in distinct where a != b {
                let qb = Keychain.attributes(.password(user: "me", host: "example.com", port: 443, scheme: b))
                let isSubset = qa.allSatisfy { key, value in
                    guard let other = qb[key] else { return false }
                    return (value as AnyObject).isEqual(other)
                }
                #expect(!isSubset, "\(a) query must not match \(b)")
            }
        }
    }

    @Test func s3AndWebdavSecretsStayIsolatedForSameAccount() async throws {
        #if os(iOS)
        let group = AppGroup.name
        #else
        let group: String? = nil
        #endif
        let keychain = Keychain(group: group)
        let host = "starport-test-\(UUID().uuidString).invalid"
        let s3 = SecretPurpose.password(user: "me", host: host, port: 443, scheme: .s3)
        let webdav = SecretPurpose.password(user: "me", host: host, port: 443, scheme: .webdav)
        defer {
            keychain.remove(s3)
            keychain.remove(webdav)
        }

        // A WebDAV secret must not be returned or overwritten by S3.
        await keychain.store("dav-password", for: webdav)
        #expect(await keychain.secret(for: s3) == nil)
        await keychain.store("s3-secret", for: s3)
        #expect(await keychain.secret(for: webdav) == "dav-password")
        #expect(await keychain.secret(for: s3) == "s3-secret")
        await keychain.store("s3-updated", for: s3)
        #expect(await keychain.secret(for: webdav) == "dav-password")
        #expect(await keychain.secret(for: s3) == "s3-updated")

        // Removing S3 leaves WebDAV intact.
        keychain.remove(s3)
        #expect(await keychain.secret(for: s3) == nil)
        #expect(await keychain.secret(for: webdav) == "dav-password")

        // Legacy S3 items stored without a security domain remain readable alongside WebDAV.
        var legacy: [CFString: Any] = [
            kSecClass: kSecClassInternetPassword, kSecAttrServer: host, kSecAttrPort: 443,
            kSecAttrAccount: "me", kSecAttrProtocol: kSecAttrProtocolHTTPS,
            kSecValueData: Data("legacy-s3".utf8),
        ]
        if let group { legacy[kSecAttrAccessGroup] = group }
        #expect(SecItemAdd(legacy as CFDictionary, nil) == errSecSuccess)
        #expect(await keychain.secret(for: s3) == "legacy-s3")
        let plain = SecretPurpose.password(user: "me", host: host, port: 443, scheme: .s3Unencrypted)
        #expect(await keychain.secret(for: plain) == nil)
        #expect(await keychain.secret(for: webdav) == "dav-password")

        // Saving a new S3 secret supersedes the legacy entry without touching WebDAV.
        await keychain.store("migrated-s3", for: s3)
        #expect(await keychain.secret(for: s3) == "migrated-s3")
        #expect(await keychain.secret(for: webdav) == "dav-password")
    }

    @Test(arguments: [(Scheme.smb, Scheme.smbUnencrypted), (.s3, .s3Unencrypted)])
    func unencryptedConnectionsHaveSecretsOfTheirOwn(encrypted: Scheme, unencrypted: Scheme) async {
        #if os(iOS)
        let keychain = Keychain(group: AppGroup.name)
        #else
        let keychain = Keychain()
        #endif
        let host = "starport-test-\(UUID().uuidString).invalid"
        let safe = SecretPurpose.password(user: "me", host: host, port: 9000, scheme: encrypted)
        let plain = SecretPurpose.password(user: "me", host: host, port: 9000, scheme: unencrypted)
        defer {
            keychain.remove(safe)
            keychain.remove(plain)
        }

        await keychain.store("safe", for: safe)
        #expect(await keychain.secret(for: plain) == nil)
        await keychain.store("plain", for: plain)
        #expect(await keychain.secret(for: safe) == "safe")
        await keychain.store("safe-2", for: safe)
        #expect(await keychain.secret(for: plain) == "plain")
        keychain.remove(safe)
        #expect(await keychain.secret(for: safe) == nil)
        #expect(await keychain.secret(for: plain) == "plain")
    }
}

struct PermissionTests {
    @Test func boxesAndNumberAgree() {
        let read = Permissions.bit(class: 0, right: 0)
        let execute = Permissions.bit(class: 2, right: 2)
        #expect(read == 0o400 && execute == 0o001)
        #expect(Permissions.special.indices.map(Permissions.bit(special:)) == [0o4000, 0o2000, 0o1000])

        // A file with 600 and one with 601.
        let edit = ModeEdit(on: 0o600, mixed: 0o001)
        #expect(edit.isOn(read) == true && edit.isOn(0o040) == false && edit.isOn(execute) == nil)
        #expect(edit.octal == "")
        #expect(edit.typing("") == edit, "they may stay different")
        #expect(edit.typing("6") == nil && edit.typing("9999") == nil)
        #expect(edit.typing("2750") == ModeEdit(on: 0o2750, mixed: 0))

        let same = edit.toggling(execute)
        #expect(same == ModeEdit(on: 0o601, mixed: 0) && same.octal == "601")
        #expect(same.typing("") == nil)
        #expect(same.toggling(execute).octal == "600")
    }

    @Test func onlySomeServersHaveThem() {
        let kinds: [SavedServer.Kind] = [.sftp, .ftpTLS, .ftpImplicitTLS, .ftpUnencrypted, .nfs]
        #expect(kinds.allSatisfy { $0.hasPermissions })
        #expect(![SavedServer.Kind.s3, .s3Unencrypted, .smb, .smbUnencrypted, .webDAV, .webDAVUnencrypted]
            .contains { $0.hasPermissions })
    }
}

struct AddressTests {
    @Test func serversKnowTheirAddress() throws {
        let server = try #require(SavedServer(url: URL(string: "ftps://me@[::1]:991/a%20b/../c")!))
        #expect(server.kind == .ftpImplicitTLS && server.host == "::1" && server.port == 991)
        #expect(server.folder == "/a b/../c")
        #expect(server.address() == "ftps://me@[::1]:991/a%20b/../c")
        #expect(server.address(of: RemotePath("/x")) == "ftps://me@[::1]:991/x")
        #expect(SavedServer(url: URL(string: "sftp://h:65536/a")!) == nil)
        #expect(SavedServer(host: "nas", folder: "Photos").address() == "sftp://nas/~/Photos")
    }

    /// The same as for every other app, see tests/addresses.json.
    @Test func addressesMeanTheSameEverywhere() throws {
        struct Case: Decodable {
            let text: String
            let scheme, host, user, folder, written: String?
            let port: UInt16?
        }
        let schemes: [String: Scheme] = [
            "sftp": .sftp, "ftp-tls": .ftpTls, "ftp-implicit-tls": .ftpImplicitTls, "ftp-unencrypted": .ftpUnencrypted,
            "s3": .s3, "s3-unencrypted": .s3Unencrypted, "smb": .smb, "smb-unencrypted": .smbUnencrypted,
            "nfs": .nfs,
            "webdav": .webdav, "webdav-unencrypted": .webdavUnencrypted,
        ]
        for item in try sharedCases([Case].self, from: "addresses.json") {
            let expected = try item.scheme.map { scheme in
                ServerAddress(
                    scheme: try #require(schemes[scheme]), host: try #require(item.host), port: item.port,
                    user: item.user ?? "", region: nil, folder: item.folder ?? "", sshKey: nil)
            }
            // The core does not say that these can be compared, but this has everything that is in them.
            let found = parseAddress(text: item.text)
            #expect(found.map(String.init(describing:)) == expected.map(String.init(describing:)), "\(item.text)")
            #expect(expected.map { $0.text() == item.written ?? item.text } ?? true, "\(item.text)")
        }
    }

    @Test func addressesLeadToSavedServers() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let saved = SavedServer(name: "Web", kind: .ftpTLS, host: "example.com", user: "me")
        try list.save(saved)
        let found = try #require(list.server(for: URL(string: "ftp://EXAMPLE.com:21/www")!))
        #expect(found.id == saved.id && found.user == "me" && found.folder == "/www")
        #expect(list.server(for: URL(string: "ftps://example.com:21")!)?.id != saved.id)
    }

    @Test func serversKeepTheirIcon() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        var draft = ServerDraft(SavedServer(kind: .s3, host: "example.com"))
        #expect(draft.server.icon == nil && draft.server.symbol == SavedServer.Kind.s3.symbol)
        draft.icon = .music
        draft.iconColor = .teal
        draft.host = "sftp://me@example.com/srv"
        #expect(draft.icon == .music && draft.iconColor == .teal, "a pasted address says nothing about it")
        try list.save(draft.server)
        #expect(ServerList(folder: folder).servers.first?.symbol == ServerIcon.music.symbol)
        #expect(list.server(for: URL(string: "sftp://example.com/www")!)?.chosenIcon == .music)
        #expect(list.server(for: URL(string: "sftp://example.com/www")!)?.chosenColor == .teal)
        #expect(ServerList(folder: folder).servers.first?.chosenColor == .teal)

        // From a newer version.
        var unknown = draft.server
        unknown.icon = "spaceship"
        unknown.iconColor = "ultraviolet"
        try list.save(unknown)
        let loaded = try #require(ServerList(folder: folder).servers.first)
        #expect(loaded.symbol == loaded.kind.symbol && loaded.chosenColor == nil)
        #expect(ServerDraft(loaded).server.icon == "spaceship")
        #expect(ServerDraft(loaded).server.iconColor == "ultraviolet")
    }

    @Test func serversCanBeRearranged() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let servers = ["a", "b", "c"].map { SavedServer(host: $0) }
        try list.add(servers)
        try list.pin([RemotePath("/srv")], on: servers[0])
        for (index, expected) in [(1, "bac"), (2, "bca"), (0, "abc"), (9, "bca"), (-1, "abc")] {
            try list.move(servers[0].id, to: index)
            #expect(list.servers.map(\.host).joined() == expected)
            #expect(ServerList(folder: folder).servers == list.servers)
        }
        #expect(list.pinned(on: servers[0].id) == [RemotePath("/srv")])
        try list.move(UUID(), to: 0)
        #expect(list.servers == servers, "one that is not saved has no place")
    }

    @Test func serversRememberTheWayThere() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let bastion = SavedServer(name: "Bastion", host: "bastion.example.com")
        try list.save(bastion)
        let file = folder.appending(path: "Servers.json")
        #expect(try !String(contentsOf: file, encoding: .utf8).contains("through"))

        var draft = ServerDraft(in: list)
        draft.host = "db.internal"
        draft.user = "me"
        #expect(draft.isComplete && draft.server.through == nil)
        draft.jumps.selected = draft.jumps.titles.count - 1
        #expect(!draft.isComplete, "it must not look like a direct connection")
        draft.jumps.typed = "me@gate:2222"
        #expect(draft.isComplete && draft.server.through?.first?.port == 2222)
        #expect(list.route(to: draft.server) == "gate → db.internal")
        draft.jumps.selected = try #require(draft.jumps.titles.firstIndex(of: "Bastion"))
        let inner = draft.server
        #expect(inner.through?.first?.server == bastion.id)
        #expect(list.route(to: inner) == "Bastion → db.internal")
        try list.save(inner)
        #expect(ServerList(folder: folder).servers == list.servers)
        let link = try #require(list.server(for: URL(string: "sftp://db.internal/srv")!))
        #expect(link.through == inner.through, "links must not lead there directly")
        draft.kind = .nfs
        #expect(draft.server.serverAddress.jumps.isEmpty)

        try list.remove(bastion.id)
        #expect(throws: StarportError.self) { try inner.serverAddress.route(known: list.known) }
    }

    @Test func questionsSayWhichServerTheyAreAbout() {
        let subject = Subject(
            server: SavedServer(name: "Bastion", host: "gate"), target: SavedServer(host: "db.internal"))
        let secret = SecretText(
            .password(user: "me", host: "gate", port: 22, attempts: [], retry: false), about: subject)
        #expect(secret.title.contains("Bastion") && secret.message.contains("db.internal"))
        let trust = TrustText(
            .unknownHost(host: "gate", algorithm: "ssh-ed25519", fingerprint: "SHA256:abc", knownAlgorithms: []),
            about: subject)
        #expect(trust.title.contains("Bastion") && trust.message.contains("db.internal"))
        let command = TrustText(
            .command(host: "db.internal", commandLine: "nc gate 22"),
            about: Subject(server: SavedServer(host: "db.internal")))
        #expect(command.fingerprint.value == "nc gate 22")
        #expect(command.isWarning, "Return must not run it")
    }

    @Test func whatCannotBeReadIsNotLost() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let file = folder.appending(path: "Certificates.json")
        let damaged = folder.appending(path: "Certificates (damaged).json")
        let text = { (url: URL) in try String(contentsOf: url, encoding: .utf8) }

        try "[{".write(to: file, atomically: true, encoding: .utf8)
        TrustedCertificates(folder: folder).trust("a", for: "example.com")
        #expect(try text(damaged) == "[{")
        #expect(TrustedCertificates(folder: folder).contains("a", for: "example.com"))

        // One that may be readable again later stays where it is, for as long as nothing else is saved.
        let before = try text(file)
        try FileManager.default.setAttributes([.posixPermissions: 0], ofItemAtPath: file.path)
        let certificates = TrustedCertificates(folder: folder)
        #expect(!certificates.contains("a", for: "example.com"))
        #expect(try text(damaged) == "[{")
        certificates.trust("b", for: "example.com")
        let second = folder.appending(path: "Certificates (damaged 2).json")
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: second.path)
        #expect(try text(second) == before)
        #expect(try text(damaged) == "[{")
        #expect(TrustedCertificates(folder: folder).contains("b", for: "example.com"))
    }

    @Test func foldersArePinnedToTheirServer() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let server = SavedServer(name: "Web", host: "example.com", user: "me")
        // There would be nothing to pin them to otherwise.
        try list.pin([RemotePath("/srv/www"), RemotePath("/etc")], on: server)
        #expect(list.servers == [server])
        var twin = server
        twin.id = UUID()
        twin.folder = "/srv"
        try list.pin([RemotePath("/srv/www/blog")], on: twin)
        list.moved(RemotePath("/srv/www"), to: RemotePath("/srv/web"), isFolder: true, on: server)
        list.unpin([RemotePath("/etc")], on: server.id)

        let again = ServerList(folder: folder)
        #expect(again.pinned(on: server.id) == [RemotePath("/srv/web")])
        #expect(again.isPinned(RemotePath("/srv/web/blog"), on: twin.id))
        try again.remove(server.id)
        #expect(ServerList(folder: folder).pinned(on: server.id).isEmpty)
    }

    @Test func pinsStayIfTheServerCannotBeRemoved() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let server = SavedServer(name: "Web", host: "example.com", user: "me")
        let pinned = [RemotePath("/srv/www")]
        try list.pin(pinned, on: server)
        // Only the list of servers cannot be written any more.
        let file = folder.appending(path: "Servers.json")
        try FileManager.default.removeItem(at: file)
        try FileManager.default.createDirectory(at: file.appending(path: "x"), withIntermediateDirectories: true)
        #expect(throws: (any Error).self) { try list.remove(server.id) }
        #expect(list.servers == [server] && list.pinned(on: server.id) == pinned)
        #expect(ServerList(folder: folder).pinned(on: server.id) == pinned)

        try FileManager.default.removeItem(at: file)
        try list.remove(server.id)
        #expect(list.servers.isEmpty && ServerList(folder: folder).pinned(on: server.id).isEmpty)
    }

    @Test func pinsDoNotFollowFilesOfTheSameName() throws {
        let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let list = ServerList(folder: folder)
        let server = SavedServer(name: "Web", kind: .s3, host: "example.com", user: "me")
        let (old, new) = (RemotePath("/bucket/photos"), RemotePath("/bucket/new"))
        try list.pin([old], on: server)
        list.moved(old, to: new, isFolder: false, on: server)
        #expect(list.pinned(on: server.id) == [old])
        list.moved(old, to: new, isFolder: true, on: server)
        #expect(list.pinned(on: server.id) == [new])
    }
}

extension AppTests {
    @Suite struct SharedPreferences {
        @Test func whatIsSetStaysThatWay() throws {
            let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
            defer {
                Preferences.open(nil)
                try? FileManager.default.removeItem(at: folder)
            }
            Preferences.open(folder)
            Preferences.showsHiddenFiles = true
            Preferences.previewLimit = 1000
            Preferences.open(folder)
            #expect(Preferences.showsHiddenFiles && Preferences.previewLimit == 1000)
        }

        @Test func nobodyIsAskedIfTheAnswerIsKnown() async throws {
            let app = try await TestApp.start(["a.txt": "old"])
            Preferences.change(.conflicts(value: .replace))
            Preferences.change(.clearTransfers(value: .whenDone))
            let connection = try app.context.connections.open(app.saved)
            let local = app.server.root.appending(path: "a.txt")
            try Data("new".utf8).write(to: local)
            let transfer = app.context.transfers.upload([local], to: RemotePath(app.server.files.path), on: connection)
            await transfer.items[0].end()
            #expect(try app.server.read("a.txt") == "new")
            try await eventually("it leaves the list") { app.context.transfers.transfers.isEmpty }
            #expect(app.isUndisturbed && transfer.isSettled)
        }
    }

    @Suite struct SharedConnections {
        @Test func anotherStartFolderDoesNotStopTransfers() async throws {
            let app = try await TestApp.start(["sub/x.txt": "x", "a.txt": "new"])
            // It waits for an answer about the file that is there already, for as long as the test needs it to.
            let answers = Answers()
            answers.resolution = .replace
            answers.isHeld = true
            let context = app.context(asking: answers)
            try context.servers.save(app.saved)
            let connection = try context.connections.open(app.saved)
            defer { context.connections.close(connection) }
            let folder = RemotePath(app.server.files.path)
            let items = try await connection.contents(of: folder)
            let item = try #require(items.first { $0.name == "a.txt" })
            #expect(connection.isEstablished)
            let target = app.server.root.appending(path: "target")
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
            try Data("old".utf8).write(to: target.appending(path: "a.txt"))
            let transfer = context.transfers.download(
                [(folder.child(name: item.rawName), item)], from: connection, to: target, existing: .fail)
            try await eventually("it asks") { answers.isAsked }

            var edited = app.saved
            edited.name = "Renamed"
            edited.folder = app.server.files.appending(path: "sub").path
            try context.servers.save(edited)
            #expect(try context.connections.open(edited) === connection)
            #expect(connection.server == edited)
            #expect(try await connection.startFolder() == RemotePath(edited.folder))
            #expect(transfer.isActive, "it was not over before")
            answers.isHeld = false
            await transfer.items[0].end()
            #expect(!transfer.wasCancelled && transfer.problems.isEmpty)
            #expect(transfer.savedFiles.map(\.lastPathComponent) == ["a.txt"])
            #expect(try String(contentsOf: target.appending(path: "a.txt"), encoding: .utf8) == "new")

            // Somewhere else is another matter.
            edited.user = "somebody-else"
            let elsewhere = try context.connections.open(edited)
            defer { context.connections.close(elsewhere) }
            #expect(elsewhere !== connection)
        }

        @Test func someServersWantToKnowWhoIsThere() async throws {
            let app = try await TestApp.start(["a.txt": "a"])
            let answers = Answers()
            let context = app.context(asking: answers)
            try context.servers.save(app.saved)
            var guarded = app.saved
            guarded.isGuarded = true
            func mayChange(to server: SavedServer?, _ presence: Presence...) async throws -> Bool {
                answers.presence = presence
                defer { #expect(answers.presence.isEmpty) }
                return try await context.servers.mayChange(app.saved.id, to: server, asking: answers)
            }
            await #expect(throws: PresenceUnavailable.self) { _ = try await mayChange(to: guarded, .unavailable) }
            #expect(try await !mayChange(to: guarded, .declined))
            #expect(try await mayChange(to: guarded, .confirmed))
            try context.servers.save(guarded)

            var other = guarded
            other.name = "Other"
            #expect(try await mayChange(to: other), "nothing is lost")
            other.host = "example.com"
            for change in [nil, app.saved, other] { #expect(try await !mayChange(to: change, .declined)) }
            #expect(try await mayChange(to: nil, .unavailable), "there must be a way out")

            // It makes no difference if somebody enters it once more.
            var twin = app.saved
            twin.id = UUID()
            for server in [guarded, twin] {
                answers.presence = [.declined, .confirmed]
                let connection = try context.connections.open(server)
                let folder = RemotePath(app.server.files.path)
                await #expect(throws: (any Error).self) { _ = try await connection.contents(of: folder) }
                #expect(!connection.isEstablished)
                #expect(try await connection.contents(of: folder).map(\.name) == ["a.txt"])
                #expect(try await connection.contents(of: folder).count == 1, "once is enough")
                #expect(answers.presence.isEmpty)
                context.connections.close(connection)
            }
            #expect(answers.purposes.last?.contains(guarded.title) == true)
        }

        @Test func onlyTheOwnerCounts() {
            #expect(PresenceCheck.presence(true, nil) == .confirmed)
            #expect(PresenceCheck.presence(false, LAError(.passcodeNotSet)) == .unavailable)
            for code in [LAError.userCancel, .authenticationFailed, .systemCancel, .notInteractive] {
                #expect(PresenceCheck.presence(false, LAError(code)) == .declined)
            }
            #expect(PresenceCheck.presence(false, nil) == .declined)
        }

        /// Most Macs cannot have both side by side.
        @Test func downloadsDoNotReplaceEachOther() async throws {
            let app = try await TestApp.start(["one": "first", "two": "second"])
            let connection = try app.context.connections.open(app.saved)
            defer { app.context.connections.close(connection) }
            func item(_ name: String) -> FileItem {
                FileItem(Entry(
                    name: Data(name.utf8), text: name, extension: "md", kind: .file, size: nil, modified: nil,
                    mode: nil, permissions: nil))
            }
            let folder = RemotePath(app.server.files.path)
            let target = app.server.root.appending(path: "target")
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
            let transfer = app.context.transfers.download(
                [
                    (folder.child(name: Data("one".utf8)), item("README.md")),
                    (folder.child(name: Data("two".utf8)), item("readme.md")),
                ], from: connection, to: target, existing: .replace)
            try await eventually("it is over") { transfer.isOver }
            #expect(transfer.problems.isEmpty)
            #expect(try String(contentsOf: target.appending(path: "README.md"), encoding: .utf8) == "first")
            #expect(try String(contentsOf: target.appending(path: "readme 2.md"), encoding: .utf8) == "second")
        }

        @Test func filesGoFromOneServerToAnother() async throws {
            let app = try await TestApp.start(["here/a.txt": "one", "here/site/b.txt": "two", "there/x": ""])
            let (here, there) = (
                app.server.files.appending(path: "here").path, app.server.files.appending(path: "there").path)
            // As far as the app is concerned, these are two servers.
            var other = app.saved
            other.id = UUID()
            other.name = "Other Server"
            other.folder = there
            try app.context.servers.save(other)
            let source = try app.context.connections.open(app.saved)
            let target = try app.context.connections.open(other)
            #expect(source !== target)
            let (from, to) = (RemotePath(here), RemotePath(there))
            func files() async throws -> [(path: RemotePath, item: FileItem)] {
                try await source.contents(of: from, fresh: true).map { (from.child(name: $0.rawName), $0) }
            }

            let copy = app.context.transfers.copy(try await files(), from: source, to: to, on: target)
            try await eventually("it is over") { copy.isOver }
            #expect(copy.problems.isEmpty && !copy.wasCancelled)
            #expect(TransferStatus(copy).title == "Copied 2 items to “there”")
            #expect(try app.server.read("there/site/b.txt") == "two" && app.server.exists("here/a.txt"))
            #expect(copy.items.allSatisfy { $0.empties == nil })

            // What it was moved out of is looked at again as well.
            var changed: [(Connection, RemotePath)] = []
            let observers = Observers()
            observers.observe(Connection.didChangeFolder) { notification in
                guard let connection = notification.object as? Connection,
                    let folder = notification.userInfo?[Connection.folderKey] as? RemotePath
                else { return }
                changed.append((connection, folder))
            }
            try app.server.add("here/c.txt", "three")
            let new = try await files().filter { $0.item.name == "c.txt" }
            let move = app.context.transfers.copy(new, from: source, to: to, on: target, isMove: true)
            try await eventually("it is over") { move.isOver }
            #expect(TransferStatus(move).title == "Moved “c.txt” to “there”")
            #expect(try app.server.read("there/c.txt") == "three" && !app.server.exists("here/c.txt"))
            try await eventually("both folders are looked at") {
                changed.contains { $0.0 === source && $0.1 == from } && changed.contains { $0.0 === target && $0.1 == to }
            }

            // Disconnect before releasing the queue so a fast copy cannot race the disconnect.
            let remaining = try await files()
            let center = app.context.transfers
            let last = center.begin(.copy, from: source, connection: target, place: to.displayName)
            for (path, item) in remaining { last.copy(path, item, from: source, to: to) }
            app.context.connections.close(source)
            center.ready(last)
            try await eventually("it waits") { last.phase == .waitingForConnection }
            #expect(!last.isActive && !last.isOver && last.problems.isEmpty)
            last.cancel()
            try await eventually("it is over") { last.isOver }
            #expect(last.wasCancelled)
        }

        /// The core has tests for everything else about this.
        @Test func transfersGoOnAfterARestart() async throws {
            let app = try await TestApp.start([:])
            let context = app.context(asking: Answers())
            try context.servers.save(app.saved)
            let connection = try context.connections.open(app.saved)
            defer { context.connections.close(connection) }
            let folder = app.server.root.appending(path: "queue")
            var center = TransferCenter(app: context, folder: folder)
            func restart() async {
                await center.stop()
                center = TransferCenter(app: context, folder: folder)
                await center.loaded()
                try? await Task.sleep(for: .milliseconds(300))
            }
            func paused(_ names: String...) throws -> Transfer {
                let transfer = center.begin(.upload, connection: connection, place: "files")
                for name in names {
                    let file = app.server.root.appending(path: name)
                    try Data(name.utf8).write(to: file)
                    transfer.upload(file, to: RemotePath(app.server.files.path))
                }
                transfer.pause()
                center.ready(transfer)
                return transfer
            }

            _ = try paused("a.txt", "b.txt")
            await restart()
            let transfer = try #require(center.transfers.first)
            #expect(transfer.phase == .paused && transfer.count == 2 && !transfer.isActive)
            #expect(TransferStatus(transfer).detail == "Paused")
            #expect(transfer.route == "To “files” on “\(app.saved.title)”")
            center.clearFinished()
            #expect(center.transfers.count == 1, "it is not finished")
            center.retry(transfer)
            try await eventually("it is over") { transfer.isOver }
            #expect(transfer.problems.isEmpty)
            #expect(try app.server.read("a.txt") == "a.txt" && app.server.read("b.txt") == "b.txt")

            try paused("c.txt").cancel()
            await restart()
            #expect(center.active.isEmpty && !app.server.exists("c.txt"))
            await center.stop()
        }

        @Test func whatWasSkippedIsNotCalledDone() async throws {
            let app = try await TestApp.start(["a.txt": "old"])
            let answers = Answers()
            let context = app.context(asking: answers)
            let connection = try context.connections.open(app.saved)
            let folder = RemotePath(app.server.files.path)
            let local = app.server.root.appending(path: "local")
            try FileManager.default.createDirectory(at: local, withIntermediateDirectories: true)
            for name in ["a.txt", "b.txt"] {
                try Data("new".utf8).write(to: local.appending(path: name))
            }
            func upload(_ names: [String]) async -> (title: String, detail: String) {
                let transfer = Transfer(.upload, connection: connection, place: "files")
                for name in names { transfer.upload(local.appending(path: name), to: folder) }
                for item in transfer.items { await item.end() }
                let status = TransferStatus(transfer)
                return (status.title, status.detail)
            }

            let partial = await upload(["a.txt", "b.txt"])
            #expect(partial.title == "Uploaded “b.txt” to “files”")
            #expect(partial.detail.hasSuffix(" – 1 skipped"), "\(partial.detail)")
            let all = await upload(["a.txt", "b.txt"])
            #expect(all.title == "Skipped 2 items")
            #expect(all.detail == "Nothing was replaced.")
            answers.resolution = .stop
            #expect(await upload(["a.txt"]).title == "Stopped: “a.txt”")
            #expect(try app.server.read("a.txt") == "old")
            context.connections.close(connection)
        }
    }
}

/// Always decides the same about conflicts, and knows nothing else.
private final class Answers: Dialogs {
    var resolution = Resolution.skip
    /// Whether the answer has to wait.
    var isHeld = false
    private(set) var isAsked = false
    /// Who the system says is there, one after another, and what that was for.
    var presence: [Presence] = []
    private(set) var purposes: [String] = []

    func confirmPresence(for purpose: PresencePurpose) async -> Presence {
        purposes.append(purpose.reason)
        return presence.removeFirst()
    }

    func secret(
        _ request: SecretRequest, about subject: Subject, on connection: Connection?
    ) async -> (secret: String, remember: Bool)? { nil }

    func trust(
        _ question: TrustQuestion, about subject: Subject, on connection: Connection?
    ) async -> (isTrusted: Bool, remember: Bool) { (false, false) }

    func conflict(over item: Transfer.Item, of transfer: Transfer) async -> ConflictAnswer {
        isAsked = true
        while isHeld, !Task.isCancelled { try? await Task.sleep(for: .milliseconds(20)) }
        return ConflictAnswer(resolution: resolution, forAll: false)
    }
}
