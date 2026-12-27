import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    /// Against the servers of `tests/servers/compose.yaml`. Skipped unless they are running.
    @Suite(.enabled("the servers in tests/servers are running") { TestServer.accepts(2121) })
    struct FTP {
        @Test(arguments: [
            (SavedServer.Kind.ftpTLS, UInt16(2121)), (.ftpTLS, 2122), (.ftpTLS, 2123), (.ftpUnencrypted, 2124),
        ])
        func everythingWorks(kind: SavedServer.Kind, port: UInt16) async throws {
            let app = try TestApp(try await TestServer())
            app.saved = SavedServer(name: "FTP", kind: kind, host: "127.0.0.1", port: port, user: "alice")
            app.browser.open(app.saved)

            let sheet = try await app.sheet()
            #expect(sheet.text.contains("Password for alice on “FTP”"))
            #expect(sheet.text.contains("not encrypted") == (kind == .ftpUnencrypted))
            try await app.enter(secret: "wonderland")
            if kind != .ftpUnencrypted { try await app.trustCertificate() }
            try await app.ready()

            // In a folder of its own, as the servers are not started anew each time.
            let home = try #require(app.browser.folder)
            let name = "app-\(UUID().uuidString.prefix(8))"
            let local = app.server.root.appending(path: name)
            try FileManager.default.createDirectory(
                at: local.appending(path: "inner"), withIntermediateDirectories: true)
            let data = Data((0..<3_000_000).map { UInt8(truncatingIfNeeded: $0 &* 7) })
            try data.write(to: local.appending(path: "data.bin"))
            try Data("hello".utf8).write(to: local.appending(path: "inner/ünï cödé.txt"))
            try app.drop(Drag([local as NSURL]))
            try await app.transfersEnd()
            try await eventually("it shows up") { app.rows.contains(name) }

            app.browser.open(home.child(name: Data(name.utf8)))
            try await app.ready()
            #expect(app.rows == ["inner", "data.bin"])
            app.files.outline.expandItem(try app.node("inner"))
            try await eventually("it opens") { app.rows == ["inner", "  ünï cödé.txt", "data.bin"] }

            try await app.edit(
                "ünï cödé.txt", saving: ["hello again", "hello again and again"], theirs: "theirs", mine: "mine")

            try app.select("inner", "data.bin")
            let target = try await app.downloadSelection()
            #expect(try Data(contentsOf: target.appending(path: "data.bin")) == data)
            #expect(try String(contentsOf: target.appending(path: "inner/ünï cödé.txt"), encoding: .utf8) == "mine")

            app.controller.goBack(nil)
            try await app.ready()
            try await app.delete(name)

            // Password and certificate are known by now.
            app.controller.disconnect(nil)
            app.browser.open(app.saved)
            try await app.ready()
            #expect(app.window.attachedSheet == nil)
        }
    }
}
