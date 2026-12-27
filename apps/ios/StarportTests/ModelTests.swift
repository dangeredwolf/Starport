import StarportCore
import Testing
import UIKit

@testable import Starport

struct TextFileTests {
    @Test(arguments: [
        Data("plain\n".utf8), Data("two\r\nlines\r\n".utf8), Data("mixed\r\nends\n".utf8), Data(),
        Data([0xef, 0xbb, 0xbf]) + Data("with a mark".utf8), Data([0xff, 0xfe, 0x41, 0x00, 0x0a, 0x00]),
        Data([0x63, 0x61, 0x66, 0xe9]), Data([0x81, 0x8d, 0x41]), Data("🐺\r\n".utf8),
    ]) func whatWasNotChangedStaysTheSame(_ data: Data) {
        #expect(TextFile(data).data == data)
    }

    /// The same as on Android, see tests/texts.json.
    @Test func textsAreWrittenTheWayTheyWere() throws {
        struct Case: Decodable {
            let what, bytes, text, edited: String
            let saved, utf8: String?
        }
        func hex(_ data: Data?) -> String? { data?.map { String(format: "%02x", $0) }.joined() }
        for item in try sharedCases([Case].self, from: "texts.json") {
            let bytes = item.bytes.filter { $0 != " " }
            let digits = Array(bytes)
            let data = Data(stride(from: 0, to: digits.count, by: 2).map { UInt8(String(digits[$0...$0 + 1]), radix: 16)! })
            var file = TextFile(data)
            #expect(Array(file.text.utf8) == Array(item.text.utf8), "\(item.what)")
            #expect(hex(file.data) == bytes, "\(item.what)")
            file.text = item.edited
            #expect(hex(file.data) == item.saved?.filter { $0 != " " }, "\(item.what)")
            guard let utf8 = item.utf8 else { continue }
            file.useUTF8()
            #expect(hex(file.data) == utf8.filter { $0 != " " }, "\(item.what)")
        }
    }
}

struct KeyTests {
    @Test func namesAreUnique() throws {
        let store = KeyStore(storage: MemoryKeys())
        let first = try store.generate(name: "Phone")
        let second = try store.generate(name: " Phone ")
        #expect(second.name == "Phone 2")
        try store.rename(second, to: "Phone")
        #expect(store.keys.map(\.name) == ["Phone", "Phone 2"])
        try store.remove(first)
        #expect(store.keys.map(\.name) == ["Phone 2"])
    }

    @Test func keysCanBePostQuantum() throws {
        let store = KeyStore(storage: MemoryKeys())
        #expect(try KeyFacts(store.generate(name: "Usual")).kind == "ssh-ed25519")
        #expect(try KeyFacts(store.generate(name: "New", kind: .mlDsa)).kind == "ssh-mldsa44-ed25519")
    }

    @Test func onlyPrivateKeysAreTaken() throws {
        let store = KeyStore(storage: MemoryKeys())
        let key = try store.generate(name: "Phone")
        let half = try #require(try describeSshKey(text: key.text).public)
        #expect(half.line.hasSuffix(" Phone"))
        #expect { try store.add(half.line, name: "x") } throws: { "\($0.localizedDescription)".contains("public half") }
        #expect(throws: (any Error).self) { try store.add("hello", name: "x") }
        // The same again is not a second one.
        #expect(try store.add(key.text, name: "y") == key)
        #expect(store.keys.count == 1)
    }

    @Test func theKeychainKeepsThem() throws {
        let storage = KeychainKeys(group: AppGroup.name)
        var key = PrivateKey(name: "Test", text: "secret")
        try storage.save(key)
        defer { try? storage.remove(key.id) }
        #expect(storage.load().contains(key))
        key.name = "Renamed"
        try storage.save(key)
        #expect(storage.load().filter { $0.id == key.id } == [key])
        try storage.remove(key.id)
        #expect(!storage.load().contains { $0.id == key.id })
    }

    @Test func theExtensionsSeeTheSamePasswords() async throws {
        #expect(AppGroup.name != nil)
        let keychain = Keychain(group: AppGroup.name)
        let purpose = SecretPurpose.password(user: "test", host: UUID().uuidString, port: 22, scheme: .sftp)
        #expect(await keychain.secret(for: purpose) == nil)
        await keychain.store("one", for: purpose)
        await keychain.store("two", for: purpose)
        #expect(await keychain.secret(for: purpose) == "two")
        keychain.remove(purpose)
    }

    @Test func passphrasesStayOnThisDeviceLikeTheirKeys() async throws {
        let group = try #require(AppGroup.name)
        let keychain = Keychain(group: group)
        func accessibility(_ purpose: SecretPurpose) -> String? {
            var query = Keychain.attributes(purpose)
            query[kSecAttrAccessGroup] = group
            query[kSecReturnAttributes] = true
            var result: CFTypeRef?
            SecItemCopyMatching(query as CFDictionary, &result)
            return (result as? [CFString: Any])?[kSecAttrAccessible] as? String
        }
        let passphrase = SecretPurpose.heldKey(id: UUID().uuidString)
        // As older versions saved it.
        var old = Keychain.attributes(passphrase)
        old[kSecAttrAccessGroup] = group
        old[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlock
        old[kSecValueData] = Data("old".utf8)
        #expect(SecItemAdd(old as CFDictionary, nil) == errSecSuccess)
        defer { keychain.remove(passphrase) }
        await keychain.store("new", for: passphrase)
        #expect(await keychain.secret(for: passphrase) == "new")
        #expect(accessibility(passphrase) == kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)

        let password = SecretPurpose.password(user: "test", host: UUID().uuidString, port: 22, scheme: .sftp)
        defer { keychain.remove(password) }
        await keychain.store("one", for: password)
        #expect(accessibility(password) == kSecAttrAccessibleAfterFirstUnlock as String)
    }

    @Test func passwordsForEncryptedConnectionsStayThere() async throws {
        let keychain = Keychain(group: AppGroup.name)
        let host = UUID().uuidString
        func purpose(_ scheme: Scheme) -> SecretPurpose {
            .password(user: "test", host: host, port: 21, scheme: scheme)
        }
        // From when all of them went by the same name.
        var old: [CFString: Any] = [
            kSecClass: kSecClassInternetPassword, kSecAttrServer: host, kSecAttrPort: 21,
            kSecAttrAccount: "test", kSecAttrProtocol: kSecAttrProtocolFTP, kSecValueData: Data("old".utf8),
        ]
        if let group = AppGroup.name { old[kSecAttrAccessGroup] = group }
        #expect(SecItemAdd(old as CFDictionary, nil) == errSecSuccess)
        old[kSecValueData] = nil
        defer { SecItemDelete(old as CFDictionary) }
        let all: [Scheme] = [.ftpTls, .ftpImplicitTls, .ftpUnencrypted]
        for scheme in all { #expect(await keychain.secret(for: purpose(scheme)) == nil) }

        await keychain.store("explicit", for: purpose(.ftpTls))
        #expect(await keychain.secret(for: purpose(.ftpUnencrypted)) == nil)
        await keychain.store("implicit", for: purpose(.ftpImplicitTls))
        await keychain.store("plain", for: purpose(.ftpUnencrypted))
        var found: [String?] = []
        for scheme in all { found.append(await keychain.secret(for: purpose(scheme))) }
        #expect(found == ["explicit", "implicit", "plain"])
        all.forEach { keychain.remove(purpose($0)) }
    }
}

struct FailureTests {
    @Test(arguments: ["192.168.1.4", "10.0.0.1", "172.20.1.1", "nas.local", "nas", "fe80::1", "169.254.3.4"])
    func theseAreNearby(_ host: String) { #expect(Failure.isLocal(host)) }

    @Test(arguments: ["example.com", "8.8.8.8", "172.32.0.1", "2001:db8::1", "fd.example.com", "10.0.0.1.example.com"])
    func theseAreNot(_ host: String) { #expect(!Failure.isLocal(host)) }
}

struct StagingTests {
    @Test func namesComeFromWhoeverKnowsBest() {
        let file = URL(filePath: "/tmp/ABC-123.jpeg")
        #expect(Staging.name(of: file, suggested: nil) == "ABC-123.jpeg")
        #expect(Staging.name(of: file, suggested: "Holiday") == "Holiday.jpeg")
        #expect(Staging.name(of: file, suggested: "Holiday.jpeg") == "Holiday.jpeg")
        #expect(Staging.name(of: file, suggested: "v1.2") == "v1.2.jpeg")
        #expect(Staging.name(of: file, suggested: "../../etc/passwd") == "ABC-123.jpeg")
        #expect(Staging.name(of: file, suggested: "a/b") == "a:b.jpeg")
        let bare = URL(filePath: "/tmp/image")
        #expect(Staging.name(of: bare, suggested: nil, type: .png) == "image.png")
        #expect(Staging.name(of: bare, suggested: "Drawing", type: .png) == "Drawing.png")
        #expect(Staging.name(of: URL(filePath: "/tmp/LICENSE"), suggested: "LICENSE", type: .plainText) == "LICENSE")
    }

    @Test func filesGoAwayWithTheirFolder() async throws {
        let source = try Staging()
        let file = source.folder.appending(path: "a.txt")
        try Data("a".utf8).write(to: file)
        var staging: Staging? = try Staging()
        let first = try #require(try await staging?.take(file))
        let second = try #require(try await staging?.take(file))
        #expect(first != second)
        #expect(first.lastPathComponent == "a.txt")
        staging = nil
        #expect(!FileManager.default.fileExists(atPath: first.path))
        #expect(FileManager.default.fileExists(atPath: file.path))
    }

    @Test func rowIDDistinguishesSameNameFileAndFolder() {
        let file = FileItem(entry("reports", size: 10))
        let dir = FileItem(entry("reports", .directory))
        let rows: Set<FolderViewController.RowID> = [.init(file), .init(dir)]
        #expect(rows.count == 2)
    }

    @Test func heldKeyPassphraseFollowsStableUUIDAcrossRenamesAndNameReuse() async throws {
        let secrets = MemorySecrets()
        let dir = FileManager.default.temporaryDirectory.appending(path: "starport-key-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let server = SavedServer(host: "example.com", user: "alice")
        let key1 = UUID().uuidString
        let key2 = UUID().uuidString

        await secrets.store("pass-1", for: .heldKey(id: key1))
        let questions = Questions(
            server: server, secrets: secrets, certificates: TrustedCertificates(folder: dir),
            dialogs: SilentDialogs())

        let renamed = await questions.savedSecret(purpose: .heldKey(id: key1))
        #expect(renamed == "pass-1")

        let recycled = await questions.savedSecret(purpose: .heldKey(id: key2))
        #expect(recycled == nil)
    }
}
