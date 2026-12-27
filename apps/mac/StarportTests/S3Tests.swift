import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct S3Addresses {
        @Test func addressesLeadToBuckets() throws {
            func server(_ address: String) throws -> SavedServer {
                let url = try #require(URL(string: address))
                return try #require(SavedServer(url: url), "\(address)")
            }
            // As Amazon's tools write them.
            var photos = try server("s3://photos/2024/summer")
            #expect(photos.kind == .s3 && photos.host == "s3.amazonaws.com")
            #expect(photos.folder == "photos/2024/summer")
            photos = try server("s3://photos")
            #expect(photos.host == "s3.amazonaws.com" && photos.folder == "photos")
            // Like those of other servers.
            photos = try server("s3://KEY@s3.example.com:9000/photos/2024")
            #expect(photos.host == "s3.example.com" && photos.port == 9000 && photos.user == "KEY")
            #expect(photos.folder == "photos/2024")
            // Endpoints, as providers show them.
            photos = try server("https://0123.r2.cloudflarestorage.com/photos")
            #expect(photos.kind == .s3 && photos.host == "0123.r2.cloudflarestorage.com")
            #expect(photos.folder == "photos")
            photos = try server("http://localhost:9000")
            #expect(photos.kind == .s3Unencrypted && photos.port == 9000 && photos.folder.isEmpty)
        }

        @Test func serversSavedBeforeThereWereRegionsStillOpen() throws {
            let old = """
                {"folder":"","host":"example.com","id":"6F9619FF-8B86-D011-B42D-00CF4FC964FF",
                "kind":"ftp-tls","name":"","user":"alice"}
                """
            let server = try JSONDecoder().decode(SavedServer.self, from: Data(old.utf8))
            #expect(server.kind == .ftpTLS && server.region == nil)
        }

        @Test func theSheetAsksForWhatS3Needs() async throws {
            let app = try TestApp(try await TestServer())
            app.controller.connectToServer(nil)
            let window = try await app.sheet()
            let sheet = try #require(window.contentViewController as? ServerSheetController)
            var saved: SavedServer?
            sheet.onDone = { server, _ in saved = server }
            #expect(!sheet.done.isEnabled)
            #expect(!window.text.contains("Region:"))

            sheet.choose("S3/compatible", in: sheet.protocolMenu)
            for label in ["Endpoint:", "Access key:", "Bucket:", "Region:", "Encryption:"] {
                #expect(window.text.contains(label))
            }
            #expect(sheet.encryption.itemTitles == ["HTTPS", "None (insecure)"])
            // Amazon, unless something else is entered.
            #expect(sheet.done.isEnabled)

            sheet.user.stringValue = "KEY"
            sheet.type("http://storage.example.com:9000/photos", into: sheet.host)
            #expect(sheet.host.stringValue == "storage.example.com")
            #expect(sheet.port.stringValue == "9000")
            #expect(sheet.folder.stringValue == "photos")
            #expect(sheet.user.stringValue == "KEY")
            #expect(sheet.encryption.title == "None (insecure)")
            #expect(window.text.contains("can read your files"))

            sheet.host.stringValue = ""
            sheet.port.stringValue = ""
            sheet.region.stringValue = "eu-west-1"
            sheet.encryption.selectItem(withTitle: "HTTPS")
            try await app.press("Connect")
            let server = try #require(saved)
            #expect(server.kind == .s3 && server.host == "s3.amazonaws.com" && server.port == nil)
            #expect(server.user == "KEY" && server.folder == "photos" && server.region == "eu-west-1")
        }
    }

    /// Against the servers of `tests/servers/compose.yaml`. Skipped unless they are running.
    @Suite(.enabled("the servers in tests/servers are running") { TestServer.accepts(2126) })
    struct S3 {
        private struct Storage {
            let kind: SavedServer.Kind
            let port: UInt16
            let accessKey: String
            let secretKey: String
        }

        private static let storages: [Storage] = [
            Storage(kind: .s3, port: 2126, accessKey: "alice", secretKey: "wonderland"),
            Storage(
                kind: .s3Unencrypted, port: 2127, accessKey: "GK0123456789abcdef01234567",
                secretKey: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
        ]

        @Test(arguments: [0, 1])
        func everythingWorks(storage: Int) async throws {
            let storage = Self.storages[storage]
            let app = try TestApp(try await TestServer())
            app.saved = SavedServer(
                name: "Storage", kind: storage.kind, host: "127.0.0.1", port: storage.port,
                user: storage.accessKey)
            app.browser.open(app.saved)
            if storage.kind == .s3 {
                #expect(!(try await app.sheet().text.contains("password")))
                try await app.trustCertificate()
            }
            #expect(try await app.sheet().text.contains("Secret key for \(storage.accessKey) on “Storage”"))
            try await app.enter(secret: "mistyped")
            #expect(try await app.sheet().text.contains("That secret key was not accepted"))
            try await app.enter(secret: storage.secretKey)
            try await app.ready()
            #expect(app.rows == ["files"])
            try await app.placesForFilesWork()
        }
    }
}
