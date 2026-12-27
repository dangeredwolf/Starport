import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct SMBAddresses {
        @Test func theSheetAsksForWhatSMBNeeds() async throws {
            let app = try TestApp(try await TestServer())
            app.controller.connectToServer(nil)
            let window = try await app.sheet()
            let sheet = try #require(window.contentViewController as? ServerSheetController)
            var saved: SavedServer?
            sheet.onDone = { server, _ in saved = server }

            // As Windows writes it.
            sheet.type(#"\\nas\files\photos"#, into: sheet.host)
            #expect(sheet.protocolMenu.title == "SMB (Windows)")
            #expect(sheet.host.stringValue == "nas")
            #expect(sheet.folder.stringValue == "files/photos")
            #expect(sheet.encryption.itemTitles == ["SMB 3", "None (insecure)"])
            #expect(sheet.encryption.title == "SMB 3")
            #expect(window.text.contains("Share:"))
            // Guests cannot use encryption.
            #expect(!sheet.done.isEnabled)
            sheet.choose("None (insecure)", in: sheet.encryption)
            #expect(sheet.done.isEnabled)
            #expect(window.text.contains("can read your files"))

            sheet.choose("SMB 3", in: sheet.encryption)
            sheet.type(#"WORK\alice"#, into: sheet.user)
            #expect(sheet.done.isEnabled)
            try await app.press("Connect")
            let server = try #require(saved)
            #expect(server.kind == .smb && server.host == "nas" && server.port == nil)
            #expect(server.user == #"WORK\alice"# && server.folder == "files/photos")
        }
    }

    /// Against the servers of `tests/servers/compose.yaml`. Skipped unless they are running.
    @Suite(.enabled("the servers in tests/servers are running") { TestServer.accepts(2128) })
    struct SMB {
        @Test(arguments: [(SavedServer.Kind.smb, UInt16(2128)), (.smbUnencrypted, 2129)])
        func everythingWorks(kind: SavedServer.Kind, port: UInt16) async throws {
            let app = try TestApp(try await TestServer())
            app.saved = SavedServer(
                name: "Drive", kind: kind, host: "127.0.0.1", port: port, user: "alice")
            app.browser.open(app.saved)
            #expect(try await app.sheet().text.contains("alice"))
            try await app.enter(secret: "mistyped")
            #expect(try await app.sheet().text.contains("not accepted"))
            try await app.enter(secret: "wonderland")
            try await app.ready()
            try await app.placesForFilesWork()
        }
    }
}
