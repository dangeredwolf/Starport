import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    /// Servers in Finder. They are mounted for real, but where nobody sees them. No test looks at the files
    /// there, as macOS would ask whoever is using this Mac whether that is all right. The core's own tests
    /// do that without macOS.
    struct Drives {
        /// Waits until nothing is mounted any more, whatever happens. The files of the server are deleted
        /// after this, and nobody should come across the same files in Finder's way of looking at them.
        private func withApp(_ files: [String: String] = [:], _ test: (TestApp) async throws -> Void) async throws {
            let app = try await TestApp.start(files)
            app.adopt(app.context.drives)
            let result: Result<Void, any Error>
            do { result = .success(try await test(app)) } catch { result = .failure(error) }
            await app.context.drives.stop()?.value
            try result.get()
        }

        /// macOS says where it really is, while Foundation likes to leave out `/private`.
        private func isMounted(_ place: URL) -> Bool {
            let isTemporary = place.path.hasPrefix("/tmp/")
            return DriveCenter.isMounted(isTemporary ? URL(filePath: "/private" + place.path) : place)
        }

        private func mounted(_ app: TestApp) async throws -> URL {
            try await eventually("it is mounted") {
                if case .failed(let error) = app.context.drives.drives.first?.state { throw error }
                return app.context.drives.drives.first?.place != nil
            }
            return try #require(app.context.drives.drives.first?.place)
        }

        /// As if Starport had been quit before it could upload this.
        private func leave(_ text: String, for path: RemotePath, in app: TestApp, slot: Int = 0) throws {
            let storage = app.context.drives.storages(for: app.saved)[slot]
            try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)
            let record = "{\"path\":\([UInt8](path.bytes)),\"base\":null,\"mode\":null}"
            try text.write(to: storage.appending(path: "00000000000000aa.data"), atomically: true, encoding: .utf8)
            try record.write(to: storage.appending(path: "00000000000000aa.json"), atomically: true, encoding: .utf8)
        }

        @Test func serversAreInFinderWhileConnected() async throws {
            try await withApp(["folder/a.txt": "a"]) { app in
                app.context.drives.start()
                try await app.open()
                let place = try await mounted(app)
                #expect(isMounted(place))
                #expect(place.lastPathComponent == "Test Server")
                #expect(app.controller.isPossible(#selector(BrowserWindowController.showInFinder)))

                let drive = try #require(app.context.drives.drives.first)
                let file = try #require(app.browser.folder).child(name: Data("folder/a.txt".utf8))
                #expect(drive.url(for: file, isFolder: false)?.path == place.path + String(decoding: file.bytes, as: UTF8.self))
                #expect(drive.url(for: RemotePath("/etc/hosts"), isFolder: false)?.path == place.path + "/etc/hosts")

                app.controller.disconnect(nil)
                try await eventually("it is gone") { app.context.drives.drives.isEmpty && !isMounted(place) }
                #expect(!FileManager.default.fileExists(atPath: place.path))
            }
        }

        @Test func drivesAreWhatTheUserMakesOfThem() async throws {
            try await withApp(["folder/a.txt": "a"]) { app in
                app.context.drives.start()
                try await app.open()
                let place = try await mounted(app)
                let drive = try #require(app.context.drives.drives.first)
                var server = app.saved
                server.name = "Renamed"
                try app.context.servers.save(server)
                try await eventually("it has the new name") { drive.place?.lastPathComponent == "Renamed" }
                let renamed = try #require(drive.place)
                #expect(isMounted(renamed) && !isMounted(place))

                server.folder = app.server.files.appending(path: "folder").path
                try app.context.servers.save(server)
                try await eventually("it begins there") {
                    drive.url(for: RemotePath(server.folder), isFolder: true)?.path == renamed.path
                }
                #expect(
                    drive.url(for: RemotePath("/etc/hosts"), isFolder: false)?.path
                        == renamed.path + "/.server/etc/hosts")
                // The system is late to tell that the last one is gone.
                try await Task.sleep(for: .milliseconds(500))
                #expect(drive.place == renamed && isMounted(renamed))
                #expect(app.context.drives.drives.count == 1 && app.context.drives.statuses.isEmpty)
            }
        }

        @Test func notEverybodyWantsThat() async throws {
            try await withApp { app in
                Preferences.mountsServers = false
                app.context.drives.start()
                try await app.open()
                try await Task.sleep(for: .milliseconds(300))
                #expect(app.context.drives.drives.isEmpty)
                Preferences.mountsServers = true
                let place = try await mounted(app)
                Preferences.mountsServers = false
                try await eventually("it is gone") { !isMounted(place) }
                Preferences.mountsServers = true
                _ = try await mounted(app)

                // Quitting waits for this.
                await app.context.drives.stop()?.value
                #expect(!isMounted(place))
                #expect(app.context.drives.stop() == nil)
            }
        }

        @Test func uploadsGoOnTheNextTime() async throws {
            try await withApp { app in
                try leave("work", for: RemotePath(app.server.files.appending(path: "a.txt").path), in: app)
                // Nobody has to open the server for that.
                app.context.drives.start()
                try await eventually("it arrives") { (try? app.server.read("a.txt")) == "work" }
                try await eventually("nothing is left") { app.context.drives.statuses.isEmpty }
                #expect(app.context.drives.unsent.isEmpty)
            }
        }

        @Test func uploadsGoOnWhereverTheyWereLeft() async throws {
            try await withApp { app in
                Preferences.mountsServers = false
                let path = RemotePath(app.server.files.appending(path: "a.txt").path)
                // Something else was using the first one at the time.
                try leave("work", for: path, in: app, slot: 1)
                app.context.drives.start()
                try await eventually("it arrives") { (try? app.server.read("a.txt")) == "work" }
                #expect(app.context.drives.drives.allSatisfy { $0.place == nil })
            }
        }

        @Test func uploadsGoOnWhereverThereAreSome() async throws {
            try await withApp { app in
                Preferences.mountsServers = false
                func path(_ name: String) -> RemotePath { RemotePath(app.server.files.appending(path: name).path) }
                try leave("stuck", for: RemotePath("/nowhere/stuck.txt"), in: app)
                try leave("one", for: path("a.txt"), in: app, slot: 1)
                try leave("two", for: path("b.txt"), in: app, slot: 2)
                app.context.drives.start()
                try await eventually("all of them arrive") {
                    (try? app.server.read("a.txt")) == "one" && (try? app.server.read("b.txt")) == "two"
                }
                try await eventually("one is stuck") { app.context.drives.stuckCount == 1 }
                try await eventually("the others are done") { app.context.drives.unsent == ["stuck.txt"] }
            }
        }

        @Test func uploadsGoOnAfterAQuickReconnect() async throws {
            try await withApp { app in
                Preferences.mountsServers = false
                try leave("work", for: RemotePath("/nowhere/b.txt"), in: app)
                app.context.drives.start()
                try await app.open()
                try await eventually("it is refused") { app.context.drives.stuckCount == 1 }
                for _ in 1...3 {
                    app.controller.disconnect(nil)
                    try await app.open()
                    try await eventually("it is known again") { app.context.drives.stuckCount == 1 }
                }
            }
        }

        @Test func otherSettingsMakeNoDifference() async throws {
            try await withApp { app in
                app.context.drives.start()
                try await app.open()
                let place = try await mounted(app)
                app.context.drives.drives.first?.ejected()
                try await eventually("it is gone") { !isMounted(place) }
                Preferences.showsHiddenFiles.toggle()
                try await Task.sleep(for: .milliseconds(300))
                #expect(app.context.drives.drives.first?.place == nil && !isMounted(place))
            }
        }

        @Test func disconnectingWhileItIsBeingMounted() async throws {
            try await withApp { app in
                app.context.drives.start()
                try await app.open()
                try await eventually("it has begun") { !app.context.drives.drives.isEmpty }
                let drive = try #require(app.context.drives.drives.first)
                app.controller.disconnect(nil)
                try await eventually("it is gone") { app.context.drives.drives.isEmpty }
                #expect(drive.isDisconnected && drive.place == nil)
            }
        }

        @Test func theUserDecidesWhatTheServerDoesNotWant() async throws {
            try await withApp(["a.txt": "a"]) { app in
                try leave("work", for: RemotePath("/nowhere/b.txt"), in: app)
                app.context.drives.start()
                try await app.open()
                try await eventually("it is refused") { app.context.drives.stuckCount == 1 }
                #expect(app.notices.count == 1)
                #expect(app.context.drives.unsent == ["b.txt"])
                let list = TransfersViewController(
                    center: app.context.transfers, edits: app.context.edits, drives: app.context.drives)
                let status = try #require(app.context.drives.statuses.first)
                let window = NSWindow(contentViewController: list)
                let table = try #require(window.all(NSTableView.self).first)
                #expect(table.numberOfRows == 1)
                _ = table.view(atColumn: 0, row: 0, makeIfNecessary: true)
                #expect(window.text.contains(status.title) && !window.text.contains("No Transfers"))
                #expect(status.title == "“b.txt” couldn't be saved to the server" && status.isProblem)
                let activity = Activity(status)
                #expect(activity.actions.map(\.label) == ["Resolve…"])

                activity.actions[0].run()
                try await app.press("Try Again")
                try await eventually("it is refused again") { app.notices.count == 2 }
                app.context.drives.statuses.first?.ask()
                try await app.press("Discard Mine")
                try await eventually("it is gone") { app.context.drives.statuses.isEmpty }
                #expect(try app.trashed.map { try String(contentsOf: $0, encoding: .utf8) } == ["work"])
                #expect(app.trashed.first?.lastPathComponent == "b.txt")
            }
        }

        @Test func whatIsLeftIsNotForgottenWhenDisconnecting() async throws {
            try await withApp(["a.txt": "a"]) { app in
                try leave("work", for: RemotePath("/nowhere/b.txt"), in: app)
                app.context.drives.start()
                try await app.open()
                try await eventually("it is refused") { app.context.drives.stuckCount == 1 }
                app.controller.disconnect(nil)
                try await eventually("it says so") {
                    app.context.drives.statuses.map(\.title) == ["“b.txt” is not on “Test Server” yet"]
                }
                #expect(app.context.drives.stuckCount == 0, "nothing can be done about it now")
                app.context.drives.clearFinished()
                #expect(app.context.drives.statuses.isEmpty)
            }
        }
    }
}
