import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Editing {
        /// Opens a file like a double click does. Returns what the other app gets to see.
        private func edit(_ name: String, in app: TestApp) async throws -> URL {
            let before = app.launched.count
            try app.select(name)
            app.controller.openSelection(nil)
            try await eventually("“\(name)” is opened") {
                if let sheet = app.window.attachedSheet { throw Timeout(description: sheet.text) }
                return app.launched.count > before
            }
            return app.launched[before].file
        }

        private func save(_ text: String, to file: URL) throws {
            try text.write(to: file, atomically: true, encoding: .utf8)
        }

        private func arrives(_ text: String, at name: String, on app: TestApp) async throws {
            try await eventually("“\(name)” contains “\(text)”") {
                (try? app.server.read(name)) == text
            }
        }

        private func settles(_ app: TestApp) async throws {
            try await eventually("everything is on the server") { app.context.edits.unsent.isEmpty }
        }

        // MARK: Without trouble

        @Test(arguments: ["outgoing", "discarded", "incoming"])
        func serverNamesDoNotCollideWithStaging(_ name: String) async throws {
            let app = try await TestApp.start(["a.txt": "one"])
            app.saved.name = name
            try app.context.servers.save(app.saved)
            try await app.open()
            let file = try await edit("a.txt", in: app)
            try save("two", to: file)
            try await arrives("two", at: "a.txt", on: app)
            try await settles(app)
            try app.context.edits.edits[0].trashChanges()
            #expect(try String(contentsOf: file, encoding: .utf8) == "two")
        }

        @Test func savingUploads() async throws {
            let app = try await app(["index.html": "one", "other.txt": ""])
            let file = try await edit("index.html", in: app)
            #expect(file.lastPathComponent == "index.html")
            #expect(file.deletingLastPathComponent().lastPathComponent == "Test Server")
            #expect(try String(contentsOf: file, encoding: .utf8) == "one")
            #expect(app.context.edits.noteworthy.isEmpty)
            #expect(app.context.transfers.transfers.isEmpty)

            // Most apps put a new file in its place.
            try save("two", to: file)
            try await arrives("two", at: "index.html", on: app)
            try await settles(app)

            // Some write into it.
            let handle = try FileHandle(forWritingTo: file)
            try handle.seekToEnd()
            try handle.write(contentsOf: Data(" three".utf8))
            try handle.close()
            try await arrives("two three", at: "index.html", on: app)
            try await settles(app)

            #expect(app.window.attachedSheet == nil)
            #expect(app.notices.isEmpty)
            #expect(app.context.edits.noteworthy.count == 1)
            #expect(try FileManager.default.contentsOfDirectory(atPath: app.server.files.path).sorted()
                == ["index.html", "other.txt"])
            // The window shows that it changed.
            try await eventually("the new size is shown") {
                try app.node("index.html").item.size == 9
            }
        }

        @Test func savingWithoutChangesUploadsNothing() async throws {
            let app = try await app(["a.txt": "same"])
            let file = try await edit("a.txt", in: app)
            let edit = app.context.edits.edits[0]
            try save("same", to: file)
            try await eventually("it is noticed") { if case .checking = edit.state { true } else { false } }
            try await settles(app)
            #expect(edit.uploaded == nil)
        }

        @Test func theLastOfManySavesWins() async throws {
            let app = try await app(["a.txt": "0"])
            let file = try await edit("a.txt", in: app)
            for number in 1...60 {
                try save("\(number)", to: file)
                try await Task.sleep(for: .milliseconds(number % 3 == 0 ? 130 : 15))
            }
            try await arrives("60", at: "a.txt", on: app)
            try await settles(app)
            #expect(try app.server.read("a.txt") == "60")
            #expect(app.window.attachedSheet == nil)
        }

        @Test func severalFilesAtOnce() async throws {
            let app = try await app(["a.txt": "a", "b.txt": "b", "folder/c.txt": "c"])
            try app.select("a.txt", "b.txt", "folder")
            app.controller.openSelection(nil)
            try await eventually("both are opened") { app.launched.count == 2 }
            for (file, _) in app.launched { try save(file.lastPathComponent + "!", to: file) }
            try await arrives("a.txt!", at: "a.txt", on: app)
            try await arrives("b.txt!", at: "b.txt", on: app)
        }

        @Test func openingAgainShowsWhatTheServerHas() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "from elsewhere")
            #expect(try await edit("a.txt", in: app) == file)
            #expect(try String(contentsOf: file, encoding: .utf8) == "from elsewhere")
            try save("mine", to: file)
            try await arrives("mine", at: "a.txt", on: app)
            #expect(app.window.attachedSheet == nil)
            #expect(app.context.edits.edits.count == 1)
        }

        @Test func linksAreFollowed() async throws {
            let app = try await app(["folder/real.txt": "one"])
            try FileManager.default.createSymbolicLink(
                atPath: app.server.files.appending(path: "link.txt").path, withDestinationPath: "folder/real.txt")
            app.controller.refresh(nil)
            try await eventually("the link shows up") { app.rows.contains("link.txt") }
            let file = try await edit("link.txt", in: app)
            try save("two", to: file)
            try await arrives("two", at: "folder/real.txt", on: app)
            let type = try FileManager.default.attributesOfItem(
                atPath: app.server.files.appending(path: "link.txt").path)[.type] as? FileAttributeType
            #expect(type == .typeSymbolicLink)
        }

        @Test func renamingIsFollowed() async throws {
            let app = try await app(["folder/a.txt": "one"])
            try await app.open("folder")
            let file = try await edit("a.txt", in: app)
            let connection = try #require(app.browser.connection)
            let folder = RemotePath(app.server.files.appending(path: "folder").path)
            let new = RemotePath(app.server.files.appending(path: "renamed").path)
            try await connection.session.rename(folder, .directory, to: new)
            connection.moved(folder, to: new, isFolder: true)
            try save("two", to: file)
            try await arrives("two", at: "renamed/a.txt", on: app)
            #expect(app.window.attachedSheet == nil)
        }

        /// On S3, there can be both under one name.
        @Test func filesDoNotFollowAFolderOfTheSameName() async throws {
            let app = try TestApp(try await TestServer())
            let server = SavedServer(name: "S3", kind: .s3, host: "example.com", user: "me")
            let (old, new) = (RemotePath("/bucket/photos"), RemotePath("/bucket/new"))
            func edit(_ path: RemotePath) -> Edit {
                Edit(WorkingCopy(of: path, named: "photos", on: server), in: .temporaryDirectory, center: app.context.edits)
            }
            let (file, inside) = (edit(old), edit(old.child(name: Data("a".utf8))))
            for edit in [file, inside] { edit.moved(from: old, to: new, isFolder: true) }
            #expect(file.path == old && inside.path == new.child(name: Data("a".utf8)))
            let next = RemotePath("/bucket/next")
            for edit in [file, inside] { edit.moved(from: old, to: next, isFolder: false) }
            #expect(file.path == next && inside.path == new.child(name: Data("a".utf8)))
        }

        /// As on Windows. Whatever else is there goes to the Trash instead of being deleted.
        @Test func otherFilesAreNotMistakenForBackups() throws {
            let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
            defer { try? FileManager.default.removeItem(at: folder) }
            let copy = WorkingCopy(
                of: RemotePath("/report.txt"), named: "report.txt", on: SavedServer(name: "Srv", host: "x"))
            let file = folder.appending(path: copy.file)
            let place = file.deletingLastPathComponent()
            try FileManager.default.createDirectory(at: place, withIntermediateDirectories: true)
            try Data("original".utf8).write(to: file)
            #expect(!copy.hasCompany(in: folder))

            for noise in [
                ".report.txt.swp", ".report.txt.swo", "report.txt~", "report.txt.bak", "report.txt.tmp", "#report.txt#",
                ".#report.txt", ".~lock.report.txt#", "~$port.txt", "~WRL0001.tmp", "Thumbs.db", ".DS_Store",
                "._report.txt",
            ] {
                try Data().write(to: place.appending(path: noise))
                #expect(!copy.hasCompany(in: folder), "\(noise)")
            }
            for name in ["final-report.txt", ".env", "report.txt.html", ".report.txt.swift", "~$notes.md"] {
                let extra = place.appending(path: name)
                try Data("keep".utf8).write(to: extra)
                #expect(copy.hasCompany(in: folder), "\(name)")
                try FileManager.default.removeItem(at: extra)
            }
            try FileManager.default.createDirectory(at: place.appending(path: "assets"), withIntermediateDirectories: true)
            #expect(copy.hasCompany(in: folder))
        }

        @Test func archivesAreDownloaded() async throws {
            #expect(["a.zip", "a.tar.gz", "a.dmg", "a.pkg", "a.jar", "a.terminal", "a.webloc"].allSatisfy { !Editors.opens($0) })
            #expect(["a.html", "a.png", "a.docx", "a.sh", "a.command", "Makefile", ".env", "a.unheard"].allSatisfy(Editors.opens))
        }

        // MARK: Conflicts

        enum Answer: String, CaseIterable {
            case keepBoth = "Keep Both"
            case replace = "Replace Theirs"
            case use = "Use Theirs"
        }

        @Test(arguments: Answer.allCases)
        func changesByOthersAreNotOverwritten(answer: Answer) async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "theirs")
            try save("mine", to: file)
            #expect(try await app.sheet().text.contains("“a.txt” was changed on the server"))
            #expect(try app.server.read("a.txt") == "theirs")
            #expect(app.notices == ["“a.txt” was changed on the server"])
            #expect(app.context.edits.unsent.count == 1)

            try await app.press(answer.rawValue)
            try await settles(app)
            switch answer {
            case .keepBoth:
                #expect(try app.server.read("a.txt") == "theirs")
                #expect(try app.server.read("a 2.txt") == "mine")
                // From now on this is about the copy.
                try save("more", to: file)
                try await arrives("more", at: "a 2.txt", on: app)
                #expect(try app.server.read("a.txt") == "theirs")
            case .replace:
                #expect(try app.server.read("a.txt") == "mine")
                try save("more", to: file)
                try await arrives("more", at: "a.txt", on: app)
            case .use:
                #expect(try app.server.read("a.txt") == "theirs")
                #expect(try String(contentsOf: file, encoding: .utf8) == "theirs")
                #expect(try app.trashed.map { try String(contentsOf: $0, encoding: .utf8) } == ["mine"])
                try save("more", to: file)
                try await arrives("more", at: "a.txt", on: app)
            }
            try await settles(app)
            #expect(app.window.attachedSheet == nil)
        }

        @Test func replacingAlsoUploadsTheOriginalContents() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "theirs")
            try save("mine", to: file)
            _ = try await app.sheet()
            try save("one", to: file)
            try await app.press("Replace Theirs")
            try await arrives("one", at: "a.txt", on: app)
        }

        @Test func failedDiscardKeepsTheWorkingCopy() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            let center = app.context.edits
            let edit = try #require(center.edits.first)
            center.trash = { _ in throw CocoaError(.fileWriteNoPermission) }
            center.remove(edit, discardingChanges: true)
            #expect(center.edits.first === edit)
            #expect(try String(contentsOf: file, encoding: .utf8) == "one")
        }

        @Test func openingWaitsForTheirVersion() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "theirs")
            try save("mine", to: file)
            try await app.press("Decide Later")
            let edit = app.context.edits.edits[0]
            let replacing = Task { try await edit.useTheirs() }
            await Task.yield()
            try await edit.prepare()
            #expect(try String(contentsOf: file, encoding: .utf8) == "theirs")
            try await replacing.value
        }

        @Test func decidingCanWait() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "theirs")
            try save("mine", to: file)
            try await app.press("Decide Later")
            let edit = app.context.edits.edits[0]
            #expect(Activity(edit).actions.map(\.label) == ["Resolve…"])

            // Saving more does not change what there is to decide.
            try save("mine again", to: file)
            try await Task.sleep(for: .milliseconds(500))
            #expect(try app.server.read("a.txt") == "theirs")
            #expect(app.window.attachedSheet == nil)

            Activity(edit).actions[0].run()
            try await app.press("Replace Theirs")
            try await arrives("mine again", at: "a.txt", on: app)
        }

        /// Even when the user has just agreed to replace an earlier version.
        @Test func replacingAppliesToWhatWasThereWhenAsked() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.add("a.txt", "theirs")
            try save("mine", to: file)
            _ = try await app.sheet()
            try app.server.add("a.txt", "even newer")
            try await app.press("Replace Theirs")
            #expect(try await app.sheet().text.contains("was changed on the server"))
            #expect(try app.server.read("a.txt") == "even newer")
            try await app.press("Decide Later")
        }

        @Test func deletedFilesCanBeSavedAgain() async throws {
            let app = try await app(["a.txt": "one", "b.txt": "one"])
            let file = try await edit("a.txt", in: app)
            let other = try await edit("b.txt", in: app)
            for name in ["a.txt", "b.txt"] {
                try FileManager.default.removeItem(at: app.server.files.appending(path: name))
            }
            try save("two", to: file)
            #expect(try await app.sheet().text.contains("“a.txt” was deleted on the server"))
            try await app.press("Save Again")
            try await arrives("two", at: "a.txt", on: app)

            try save("two", to: other)
            #expect(try await app.sheet().text.contains("“b.txt” was deleted on the server"))
            try await app.press("Discard Mine")
            #expect(!app.server.exists("b.txt"))
            #expect(try app.trashed.map { try String(contentsOf: $0, encoding: .utf8) } == ["two"])
            #expect(app.context.edits.edits.map(\.name) == ["a.txt"])
            #expect(app.context.edits.unsent.isEmpty)
        }

        @Test func oneQuestionAfterAnother() async throws {
            let app = try await app(["a.txt": "one", "b.txt": "one"])
            let files = [try await edit("a.txt", in: app), try await edit("b.txt", in: app)]
            for name in ["a.txt", "b.txt"] { try app.server.add(name, "theirs") }
            for file in files { try save("mine", to: file) }
            try await eventually("both are in conflict") {
                app.context.edits.edits.allSatisfy(\.needsDecision)
            }
            _ = try await app.sheet()
            try await app.press("Replace Theirs")
            _ = try await app.sheet()
            try await app.press("Replace Theirs")
            try await arrives("mine", at: "a.txt", on: app)
            try await arrives("mine", at: "b.txt", on: app)
            try await settles(app)
            #expect(app.window.attachedSheet == nil)
        }

        // MARK: Failures

        @Test func whatCannotBeSavedIsKept() async throws {
            let app = try await app(["folder/a.txt": "one"])
            let folder = app.server.files.appending(path: "folder")
            try await app.open("folder")
            let file = try await edit("a.txt", in: app)
            func allow(_ mode: Int) throws {
                try FileManager.default.setAttributes([.posixPermissions: mode], ofItemAtPath: folder.path)
                try FileManager.default.setAttributes(
                    [.posixPermissions: mode], ofItemAtPath: folder.appending(path: "a.txt").path)
            }
            try allow(0o555)
            defer { try? allow(0o755) }
            try save("two", to: file)
            let text = try await app.sheet().text
            #expect(text.contains("“a.txt” couldn't be saved to the server"))
            #expect(text.contains("\nPermission denied"))
            #expect(app.context.edits.unsent.count == 1)

            try allow(0o755)
            try await app.press("Try Again")
            try await arrives("two", at: "folder/a.txt", on: app)
            try await settles(app)
        }

        @Test func changesWaitForTheServer() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            try app.server.stop()
            try save("two", to: file)
            let edit = app.context.edits.edits[0]
            try await eventually("it fails", within: .seconds(30)) {
                if case .waiting = edit.state { true } else { false }
            }
            #expect(app.notices == ["“a.txt” is not on the server yet"])
            #expect(app.context.edits.unsent.count == 1)
            #expect(app.window.attachedSheet == nil)

            try await app.server.start()
            try await arrives("two", at: "a.txt", on: app)
            try await settles(app)
            // Trying again did not mean telling again.
            #expect(app.notices.count == 1)
        }

        @Test func disconnectingDoesNotGetInTheWay() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            app.controller.disconnect(nil)
            #expect(app.context.connections.all.isEmpty)
            try save("two", to: file)
            try await arrives("two", at: "a.txt", on: app)
        }

        // MARK: From one start to the next

        /// The app after quitting and opening it again.
        private func relaunch(_ app: TestApp, meanwhile: () async throws -> Void) async throws -> AppContext {
            app.context.edits.stop()
            app.context.connections.all.forEach(app.context.connections.close)
            try await meanwhile()
            let context = AppContext(
                folder: app.server.root.appending(path: "support"), secrets: app.secrets,
                sshConfig: app.server.path("ssh_config"))
            app.adopt(context.edits)
            context.edits.restore()
            return context
        }

        @Test func changesSurviveQuitting() async throws {
            let app = try await app(["a.txt": "one", "b.txt": "one"])
            let file = try await edit("a.txt", in: app)
            _ = try await edit("b.txt", in: app)
            try app.server.stop()
            try save("two", to: file)
            try await eventually("it is noticed") { !app.context.edits.unsent.isEmpty }
            let context = try await relaunch(app) { try await app.server.start() }
            defer { context.edits.stop() }
            #expect(context.edits.edits.count == 2)
            try await arrives("two", at: "a.txt", on: app)
            try await eventually("it is settled") { context.edits.unsent.isEmpty }
            // The app that has it open is still there, and saves again.
            try save("three", to: file)
            try await arrives("three", at: "a.txt", on: app)
            #expect(try app.server.read("b.txt") == "one")
            #expect(app.window.attachedSheet == nil)
        }

        /// Also if they were saved while Starport was not running.
        @Test func changesByOthersAreNoticedAfterQuitting() async throws {
            let app = try await app(["a.txt": "one"])
            let file = try await edit("a.txt", in: app)
            let context = try await relaunch(app) {
                try save("mine", to: file)
                try app.server.add("a.txt", "theirs")
            }
            defer { context.edits.stop() }
            #expect(try await app.sheet().text.contains("was changed on the server"))
            #expect(try app.server.read("a.txt") == "theirs")
            try await app.press("Decide Later")
        }

        @Test func oldCopiesAreCleanedUp() async throws {
            let app = try await app(["a.txt": "one", "b.txt": "one", "c.txt": "one"])
            var files: [URL] = []
            for name in ["a.txt", "b.txt", "c.txt"] { files.append(try await edit(name, in: app)) }
            let context = try await relaunch(app) {
                for file in files {
                    let folder = file.deletingLastPathComponent().deletingLastPathComponent()
                    var copy = try WorkingCopy.load(from: folder)
                    copy.used = .now - EditCenter.shelfLife - 60
                    try copy.save(in: folder)
                }
                // One has changes, and next to another there is something that is not ours.
                try save("two", to: files[1])
                try save("notes", to: files[2].deletingLastPathComponent().appending(path: "notes.txt"))
            }
            defer { context.edits.stop() }
            try await eventually("they are gone") { context.edits.edits.map(\.name) == ["b.txt"] }
            #expect(files.map { FileManager.default.fileExists(atPath: $0.path) } == [false, true, false])
            #expect(app.trashed.count == 1)
            #expect(FileManager.default.fileExists(atPath: app.trashed[0].appending(path: "notes.txt").path))
            try await arrives("two", at: "b.txt", on: app)
        }

        @Test func slowCleanupEndsTheAppOnlyOnce() async throws {
            for (work, limit) in [(300, 50), (50, 300)] {
                var (ends, isCleanedUp) = (0, false)
                AppDelegate.finish(within: .milliseconds(limit), then: { ends += 1 }) {
                    try? await Task.sleep(for: .milliseconds(work))
                    isCleanedUp = true
                }
                try await eventually("it ends") { ends == 1 }
                #expect(isCleanedUp == (work < limit))
                // Until the slower one is over as well.
                try await Task.sleep(for: .milliseconds(500))
                #expect(ends == 1 && isCleanedUp)
            }
        }

        @Test func quittingWarnsAboutUnsentChanges() throws {
            #expect(QuitWarning(transfers: 0, unsent: []) == nil)
            let one = try #require(QuitWarning(transfers: 0, unsent: ["a.txt"]))
            #expect(one.title == "Quit before your changes are on the server?")
            #expect(one.detail.contains("You changed “a.txt”"))
            let both = try #require(QuitWarning(transfers: 2, unsent: ["a.txt", "b.txt"]))
            #expect(both.title == "Quit while files are being transferred?")
            #expect(both.detail.contains("2 transfers") && both.detail.contains("2 files"))
        }

        // MARK: Choosing apps

        @Test func scriptsAreNotRun() {
            let terminals = ["com.apple.Terminal", "com.googlecode.iterm2"]
            for name in ["a.command", "a.tool", "a.sh", "a.zsh"] {
                for isText in [true, false] {
                    let app = Editors.app(for: name, isText: isText)
                    #expect(app != nil && !terminals.contains(app.flatMap { Bundle(url: $0)?.bundleIdentifier } ?? ""))
                }
            }
        }

        @Test func appsCanBeChosen() async throws {
            let app = try await app(["a.txt": "one"])
            let preview = URL(filePath: "/System/Applications/Preview.app")
            let item = NSMenuItem()
            item.representedObject = preview
            try app.select("a.txt")
            app.controller.openWith(item)
            try await eventually("it is opened") { app.launched.count == 1 }
            #expect(app.launched[0].app == preview)
            #expect(Editors.chosen(for: "b.txt") == nil)

            app.controller.alwaysOpenWith(item)
            try await eventually("it is opened") { app.launched.count == 2 }
            #expect(Editors.app(for: "b.TXT", isText: true)?.lastPathComponent == "Preview.app")
            #expect(Editors.chosen(for: "b.html") == nil)

            item.representedObject = nil
            app.controller.alwaysOpenWith(item)
            #expect(Editors.chosen(for: "b.txt") == nil)
        }

        @Test func theMenuOffersApps() throws {
            let menu = NSMenu()
            OpenWithMenu.add(to: menu)
            #expect(menu.items.map(\.title) == ["Open With", "Always Open With"])
            let submenu = try #require(menu.items[0].submenu)
            let delegate = try #require(submenu.delegate as? OpenWithMenu)
            delegate.fill(submenu, for: ["a.txt"])
            let titles = submenu.items.map(\.title)
            #expect(titles.first?.hasSuffix("(default)") == true)
            #expect(titles.contains { $0.hasPrefix("TextEdit") })
            #expect(titles.last == "Other…")
            submenu.removeAllItems()
            delegate.fill(submenu, for: [])
            #expect(submenu.items.map(\.isEnabled) == [false])
        }
    }
}
