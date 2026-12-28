import AppIntents
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Shortcuts {
        private func start(_ files: [String: String] = [:], isKnown: Bool = true) async throws -> (TestApp, ShortcutSupport) {
            let app = try await TestApp.start(files, isKnown: isKnown)
            return (app, ShortcutSupport(app: app.context) { _, _ in })
        }

        private func local(_ app: TestApp, _ name: String, _ contents: String) throws -> URL {
            let file = app.server.root.appending(path: "local/\(name)")
            try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try contents.write(to: file, atomically: true, encoding: .utf8)
            return file
        }

        @Test func foldersAreListed() async throws {
            let (app, support) = try await start(["b.txt": "12345", "a/x": "", ".hidden": ""])
            let root = app.server.files.path
            let items = try await support.list(app.saved.id, folder: root, hidden: false)
            #expect(items.map(\.item.name) == ["a", "b.txt"])
            #expect(items.map(\.path.text) == ["\(root)/a", "\(root)/b.txt"])
            #expect(try await support.list(app.saved.id, folder: root, hidden: true).count == 3)
            let file = RemoteItemEntity(items[1].path, items[1].item)
            #expect(file.name == "b.txt" && file.size == 5 && !file.isFolder)
        }

        @Test func pathsAreUnderstoodAsTyped() async throws {
            let (app, support) = try await start()
            var server = app.saved
            server.folder = "/srv/www"
            let connection = try app.context.connections.open(server)
            for (typed, meant) in [
                "": "/srv/www", " ": "/srv/www", "logs": "/srv/www/logs", "logs/old/": "/srv/www/logs/old",
                "/": "/", "/etc//ssh/": "/etc/ssh", "./a": "/srv/www/a", "../b": "/srv/b",
            ] {
                #expect(try await support.resolve(typed, on: connection).text == meant, "\(typed)")
            }
            #expect(try await support.resolve(nil, on: connection).text == "/srv/www")
            let home = try await connection.session.home()
            #expect(try await support.resolve("~/x", on: connection) == home.child(name: Data("x".utf8)))
            // Without a folder of its own, all there is at first are the buckets.
            let s3 = SavedServer(kind: .s3, host: "s3.example.com", user: "KEY")
            let buckets = try app.context.connections.open(s3)
            #expect(try await support.resolve("bucket/a", on: buckets).text == "/bucket/a")
        }

        @Test func filesAreUploadedAndWindowsShowThem() async throws {
            let (app, support) = try await start(["a.txt": "theirs", "sub/x": ""])
            try await app.open()
            let file = try local(app, "a.txt", "mine")
            let id = app.saved.id

            var totals: [Totals] = []
            let both = try await support.upload([file], to: nil, on: id, existing: .keepBoth) { totals.append($0) }
            #expect(both.map(\.displayName) == ["a 2.txt"])
            #expect(totals.last?.filesDone == 1)
            #expect(try app.server.read("a.txt") == "theirs")
            try await eventually("it shows up") { try app.listed.contains("a 2.txt") }

            await #expect(throws: ShortcutError.self) {
                try await support.upload([file], to: nil, on: id, existing: .fail)
            }
            #expect(try app.server.read("a.txt") == "theirs")
            _ = try await support.upload([file], to: nil, on: id, existing: .replace)
            #expect(try app.server.read("a.txt") == "mine")
        }

        @Test func filesAreDownloaded() async throws {
            let (app, support) = try await start(["notes.txt": "hello", "folder/x": ""])
            let root = app.server.files.path
            let file = try await support.download("\(root)/notes.txt", from: app.saved.id)
            #expect(file.lastPathComponent == "notes.txt")
            #expect(try String(contentsOf: file, encoding: .utf8) == "hello")
            try FileManager.default.removeItem(at: file.deletingLastPathComponent())

            for wrong in ["folder", "missing.txt"] {
                await #expect(throws: ShortcutError.self) {
                    try await support.download("\(root)/\(wrong)", from: app.saved.id)
                }
            }
        }

        @Test func foldersAreMadeOnlyOnce() async throws {
            let (app, support) = try await start(["file": ""])
            let root = app.server.files.path
            for _ in 1...2 {
                #expect(try await support.makeFolder("\(root)/today", on: app.saved.id).text == "\(root)/today")
            }
            #expect(app.server.exists("today"))
            await #expect(throws: ShortcutError.self) { try await support.makeFolder("\(root)/file", on: app.saved.id) }
        }

        @Test func nothingIsAskedWhileNobodyIsLooking() async throws {
            let (app, support) = try await start(["a.txt": ""], isKnown: false)
            do {
                _ = try await support.list(app.saved.id, folder: nil, hidden: false)
                Issue.record("An unknown server was trusted.")
            } catch let error as ShortcutError {
                #expect(error.localizedDescription.contains("Open Starport and connect to it there once"))
            }
            #expect(app.isUndisturbed)
            await #expect(throws: ShortcutError.self) { try await support.list(UUID(), folder: nil, hidden: false) }
        }

        @Test func actionsUseTheSuppliedParameters() async throws {
            let (app, support) = try await start()
            let query = ServerQuery()
            query.support = support
            let server = try #require(try await query.suggestedEntities().first)
            #expect(server.id == app.saved.id && server.name == "Test Server")
            #expect(try await query.entities(matching: "test").count == 1)
            #expect(try await query.entities(for: [app.saved.id, UUID()]).count == 1)

            // Only the system can supply the execution context for performBackgroundTask.
            let upload = UploadFiles()
            upload.support = support
            upload.files = [IntentFile(data: Data("hello".utf8), filename: "from a shortcut.txt")]
            upload.server = server
            upload.folder = app.server.files.path
            upload.ifExists = .keepBoth
            let paths = try await upload.transfer().value
            #expect(paths == ["\(app.server.files.path)/from a shortcut.txt"])
            #expect(try app.server.read("from a shortcut.txt") == "hello")

            let download = DownloadFile()
            download.support = support
            download.server = server
            download.path = try #require(paths?.first)
            let file = try #require(try await download.transfer().value)
            #expect(file.filename == "from a shortcut.txt")
            #expect(file.data == Data("hello".utf8))
        }

        @Test func reusedConnectionResolvesRelativePathsAgainstSavedFolder() async throws {
            let (app, support) = try await start(["alpha/a.txt": "a", "beta/b.txt": "b"])
            // Establish a connection whose start folder is `alpha` (e.g. from opening a URL or before editing).
            var old = app.saved
            old.folder = app.server.files.appending(path: "alpha").path
            let connection = try app.context.connections.open(old)
            _ = try await connection.contents(of: RemotePath(old.folder))
            #expect(connection.isEstablished)

            // Update the saved server's start folder to `beta`.
            var updated = app.saved
            updated.folder = app.server.files.appending(path: "beta").path
            try app.context.servers.save(updated)

            // Shortcut reuses the established connection but must resolve against `beta`.
            let items = try await support.list(updated.id, folder: nil, hidden: false)
            #expect(items.map(\.item.name) == ["b.txt"])
            #expect(items.map(\.path.text) == ["\(updated.folder)/b.txt"])
        }
    }
}
