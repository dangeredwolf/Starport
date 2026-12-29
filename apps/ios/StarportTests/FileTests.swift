import StarportCore
import SwiftUI
import Testing
import UIKit

@testable import Starport

extension AppTests {
    @Suite struct Files {
        private func start(_ files: [String: String] = ["a.txt": "one", "folder/inside.txt": "two"]) async throws -> TestApp {
            let server = try TestServer()
            for (name, contents) in files { try server.add(name, contents) }
            let app = try await TestApp(server)
            try await app.open("")
            return app
        }

        @Test func newFoldersAppear() async throws {
            let app = try await start()
            try app.folder.newFolder()
            try await app.press("Create", text: "Zebra")
            try await eventually("it appears") { try app.names == ["folder", "Zebra", "a.txt"] }
            #expect(app.server.exists("Zebra"))
        }

        /// Somebody on the SSH server in tests/servers, as nobody can use sudo here without a password.
        @Test(.enabled("needs tests/servers") { TestServer.accepts(2125) })
        func whatIsRefusedEntersSudoModeAndStaysInIt() async throws {
            let app = try await TestApp(try TestServer(), hasKey: false)
            let login = SecretPurpose.password(user: "alice", host: "127.0.0.1", port: 2125, scheme: .sftp)
            await app.secrets.store("wonderland", for: login)
            let server = SavedServer(name: "Real Server", host: "127.0.0.1", port: 2125, user: "alice")
            try app.context.servers.save(server)
            app.main.open(server, folder: RemotePath("/srv"))
            try await app.answer(0)
            try await app.ready()
            let ordinary = try #require(app.folder.browser.connection)
            let name = "ios-\(UUID().uuidString.prefix(8))"

            try app.folder.newFolder()
            try await app.press("Create", text: name)
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Enter Sudo Mode?")
            #expect(alert.message?.contains("Creating “/srv/\(name)” requires elevated permissions.") == true)
            #expect(alert.textFields?.last?.text == "wonderland")
            try await app.press("Enter Sudo Mode")
            try await eventually("it appears") { try app.names.contains(name) }
            let elevated = try #require(app.folder.browser.connection)
            #expect(elevated.ordinary === ordinary && !elevated.isClosed)
            #expect(try app.folder.navigationItem.prompt == "Sudo mode")

            // In there as well, and after coming back.
            try app.folder.push(RemotePath("/srv/\(name)"))
            try await app.ready()
            try app.folder.newFolder()
            try await app.press("Create", text: "inside")
            try await eventually("it is there") { try app.names.contains("inside") }
            #expect(try app.folder.browser.connection === elevated)
            app.main.folders.popViewController(animated: false)
            try await app.ready()
            #expect(try app.folder.browser.connection === elevated && !elevated.isClosed)

            try app.folder.delete([app.item(name)])
            try await app.press("Delete")
            try await app.transfersEnd()
            try await eventually("it is gone") { try !app.names.contains(name) }
            #expect(app.isUndisturbed)

            // Entering it further down is good for the folders that lead there, too.
            try app.folder.browser.exitSudo()
            try await app.ready()
            #expect(try app.folder.browser.connection === ordinary && elevated.isClosed)
            try app.folder.push(RemotePath("/srv/test"))
            try await app.ready()
            try app.folder.push(RemotePath("/srv"))
            try await app.ready()
            try app.folder.newFolder()
            try await app.press("Create", text: name)
            try await app.press("Enter Sudo Mode")
            try await eventually("it appears") { try app.names.contains(name) }
            try app.folder.delete([app.item(name)])
            try await app.press("Delete")
            try await eventually("it is gone") { try !app.names.contains(name) }
            let again = try app.folder.browser.connection
            app.main.folders.popViewController(animated: false)
            #expect(try app.folder.browser.connection === again && again?.isClosed == false)
        }

        @Test func newSymbolicLink() async throws {
            let app = try await start()
            try app.folder.newSymlink()
            let alert = try await app.presented(UIAlertController.self)
            let target = try #require(alert.textFields?.last)
            target.text = "folder/inside.txt"
            target.sendActions(for: .editingChanged)
            #expect(alert.preferredAction?.isEnabled == false)
            try await app.press("Create", text: "link")
            try await eventually("the link appears") { try app.names.contains("link") }
            #expect(try app.item("link").kind == .symlink)
            #expect(try app.server.read("link") == "two")
        }

        @Test func showOriginalOfSymbolicLink() async throws {
            let app = try await start()
            let fm = FileManager.default
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "link").path, withDestinationPath: "folder/inside.txt")
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "broken").path, withDestinationPath: "folder/missing.txt")
            try app.folder.refreshFolder()
            try await eventually("the links appear") { try app.names.contains("link") }

            try app.folder.showOriginal(app.item("link"))
            try await eventually("opens the original's folder") {
                try app.folder.folder?.displayName == "folder" && app.names == ["inside.txt"]
            }

            try app.folder.navigationController?.popViewController(animated: false)
            try await eventually("back at the links folder") { try app.names.contains("broken") }
            try app.folder.showOriginal(app.item("broken"))
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Couldn't show the original of “broken”")
            try await app.press("OK")
        }

        @Test func filesCanBeRenamed() async throws {
            let app = try await start()
            try app.folder.rename(app.item("a.txt"))
            let alert = try await app.presented(UIAlertController.self)
            let field = try #require(alert.textFields?.first)
            // Only the part before the dot is selected.
            #expect(field.selectedTextRange.flatMap(field.text(in:)) == "a")
            try await app.press("Rename", text: "b.txt")
            try await eventually("it has a new name") { try app.names == ["folder", "b.txt"] }
            #expect(try app.server.read("b.txt") == "one")
        }

        @Test func permissionsCanBeChanged() async throws {
            let app = try await start()
            try app.server.allow(0o644, "a.txt")
            try app.server.allow(0o755, "folder")
            try app.folder.changePermissions(of: [app.item("a.txt"), app.item("folder")])
            let sheet = try await app.presented(UIHostingController<PermissionsView>.self)
            #expect(sheet.rootView.title == "Permissions of 2 items")
            // What differs stays that way.
            sheet.rootView.onApply(ModeEdit(on: 0o664, mixed: 0o111))
            try await eventually("they are changed") { try app.server.mode("a.txt") == 0o664 }
            try await eventually("both are changed") { try app.server.mode("folder") == 0o775 }
            try await eventually("they are shown") { try app.item("a.txt").permissions == "rw-rw-r--" }
        }

        @Test func infoAddsUpWhatIsInFolders() async throws {
            let app = try await start()
            try app.folder.showInfo([app.item("a.txt"), app.item("folder")])
            let sheet = try await app.presented(UIHostingController<InfoView>.self)
            #expect(sheet.rootView.files.map(\.item.name).sorted() == ["a.txt", "folder"])
            #expect(sheet.rootView.onPermissions != nil)
            let measure = sheet.rootView.session.measure(sheet.rootView.files)
            defer { measure.end() }
            var totals = measure.state()
            while totals.isRunning { totals = try await measure.changed(after: totals) }
            #expect(totals.folders == 1 && totals.missed == 0)
            #expect(totals.contentsText(of: sheet.rootView.files.map(\.item))?.hasSuffix("1 folder") == true)
        }

        @Test func deletingAsksFirst() async throws {
            let app = try await start()
            try app.folder.delete([app.item("a.txt"), app.item("folder")])
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Delete 2 items from “Test Server”?")
            #expect(alert.message?.contains("cannot be undone") == true)
            #expect(app.server.exists("a.txt"))
            try await app.press("Delete")
            try await eventually("they are gone") { try app.names.isEmpty }
            #expect(!app.server.exists("folder"))
        }

        @Test func filesMoveIntoFolders() async throws {
            let app = try await start()
            try app.folder.move([app.item("a.txt")])
            let picker = try await app.presented(FolderPickerViewController.self)
            #expect(picker.title == "files")
            try app.folder.dismiss(animated: false)
            let folder = try #require(try app.folder.folder)
            let connection = try #require(try app.folder.connection)
            try app.folder.move(
                [(folder.child(name: Data("a.txt".utf8)), app.item("a.txt"))],
                to: folder.child(name: Data("folder".utf8)), of: connection)
            try await eventually("it is gone from here") { try app.names == ["folder"] }
            #expect(try app.server.read("folder/a.txt") == "one")
        }

        @Test func filesCanGoToAnotherServer() async throws {
            let app = try await start(["here/a.txt": "one", "there/x": ""])
            #expect(try app.folder.otherServers.isEmpty)
            var other = app.saved
            other.id = UUID()
            other.name = "Other Server"
            other.folder = app.server.files.appending(path: "there").path
            try app.context.servers.save(other)
            #expect(try app.folder.otherServers.map(\.title) == ["Other Server"])

            try app.folder.copyToServer([app.item("here")])
            let servers = try await app.presented(ServerPickerViewController.self)
            servers.tableView(servers.tableView, didSelectRowAt: IndexPath(row: 0, section: 0))
            let picker = try await app.presented(FolderPickerViewController.self)
            try await eventually("it can be put there") { picker.toolbarItems?.last?.isEnabled == true }
            let buttons = (picker.toolbarItems ?? []).compactMap { $0.title }.filter { !$0.isEmpty }
            #expect(buttons.suffix(2) == ["Move Here", "Copy Here"])
            picker.toolbarItems?.first { $0.title == "Move Here" }?.primaryAction?.performWithSender(nil, target: nil)
            try await app.transfersEnd()
            #expect(try app.server.read("there/here/a.txt") == "one")
            try await eventually("it is gone from here") { try app.names == ["there"] }
        }

        @Test func movingNeverReplacesAnything() async throws {
            let app = try await start(["a.txt": "mine", "folder/a.txt": "theirs"])
            let folder = try #require(try app.folder.folder)
            let connection = try #require(try app.folder.connection)
            try app.folder.move(
                [(folder.child(name: Data("a.txt".utf8)), app.item("a.txt"))],
                to: folder.child(name: Data("folder".utf8)), of: connection)
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Some files couldn't be moved")
            #expect(try app.server.read("folder/a.txt") == "theirs")
            #expect(try app.server.read("a.txt") == "mine")
        }

        @Test func uploadsAskBeforeReplacing() async throws {
            let app = try await start()
            let staging = try Staging()
            let file = staging.folder.appending(path: "a.txt")
            try Data("new".utf8).write(to: file)
            func copies() throws -> Set<String> {
                Set(try FileManager.default.contentsOfDirectory(atPath: Staging.home.path))
            }
            let before = try copies()
            try app.folder.upload([file])
            let question = try await app.question().question
            #expect(question.title == "“a.txt” already exists in “files”")
            try await app.answer(1)
            try await app.transfersEnd()
            #expect(try app.server.read("a.txt") == "one")
            #expect(try app.server.read("a 2.txt") == "new")
            try await eventually("it appears") { try app.names.contains("a 2.txt") }
            // The copy that was uploaded is of no more use.
            try await eventually("it is gone") { try copies().isSubset(of: before) }
        }

        @Test func droppedFilesKeepTheirNames() async throws {
            let app = try await start()
            let provider = NSItemProvider()
            provider.suggestedName = "report"
            provider.registerDataRepresentation(forTypeIdentifier: "public.png", visibility: .all) {
                $0(Data("not really".utf8), nil)
                return nil
            }
            try app.folder.upload([provider])
            try await app.transfersEnd()
            #expect(try app.server.read("report.png") == "not really")
        }

        @Test func downloadsEndUpInTheFilesApp() async throws {
            let app = try await start(["Test \(UUID().uuidString).txt": "one"])
            let name = try #require(try app.names.first)
            let target = URL.documentsDirectory.appending(path: name)
            defer { try? FileManager.default.removeItem(at: target) }
            try app.folder.download([app.item(name)])
            try await app.transfersEnd()
            #expect(try String(contentsOf: target, encoding: .utf8) == "one")
        }

        @Test func sharingIncompleteFolderReportsProblemsInsteadOfActivitySheet() async throws {
            let app = try await start(["target/inside.txt": "ok", "broken/good.txt": "good"])
            try FileManager.default.createSymbolicLink(
                atPath: app.server.files.appending(path: "broken/linkdir").path, withDestinationPath: "../target")
            try app.folder.share([app.item("broken")], from: nil)
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Couldn't get the files from the server")
        }

        @Test func backgroundTransfersOnlyAutoRetryEligibleWorkFromThisSuspension() async throws {
            let app = try await start(["a.txt": "keep"])
            let connection = try app.context.connections.open(app.saved)
            let background = BackgroundTransfers(app: app.context)
            let root = RemotePath(app.server.files.path)

            // 1. A historical transient failure (wasInterrupted == true) must NOT be retried on foreground.
            var unreachableServer = app.saved
            unreachableServer.id = UUID()
            unreachableServer.port = 1
            let deadConnection = try app.context.connections.open(unreachableServer)
            var endings = 0
            let historical = app.context.transfers.begin(
                .download, connection: deadConnection, place: "Docs", endsWithApp: true)
            let onItemEnd = historical.onItemEnd
            historical.onItemEnd = {
                endings += 1
                onItemEnd($0)
            }
            historical.download(
                root.child(name: Data("a.txt".utf8)), FileItem(entry("a.txt")),
                to: app.server.root.appending(path: "out.txt"), existing: .keepBoth)
            app.context.transfers.ready(historical)
            try await eventually("historical failed transiently", within: .seconds(20)) { !historical.isActive }
            #expect(historical.isSafeToRetry)
            background.left()
            background.cameBack()
            try await Task.sleep(for: .milliseconds(200))
            #expect(endings == 1 && !historical.isActive)

            // 2. Destructive work (delete and .replace) suspended in background is NOT auto-retried.
            let deleteTransfer = app.context.transfers.delete(
                [(root.child(name: Data("a.txt".utf8)), FileItem(entry("a.txt", size: 4)))],
                on: connection)
            deleteTransfer.suspend()
            try await eventually("delete ended") { !deleteTransfer.isActive }
            #expect(!deleteTransfer.isSafeToRetry)

            let staging = try Staging()
            let file = staging.folder.appending(path: "big.bin")
            try Data(repeating: 0x41, count: 4_000_000).write(to: file)
            let replaceTransfer = app.context.transfers.begin(
                .upload, connection: connection, place: "files", endsWithApp: true)
            replaceTransfer.upload(file, to: root, existing: .replace)
            replaceTransfer.suspend()
            try await eventually("replace ended") { !replaceTransfer.isActive }
            #expect(!replaceTransfer.isSafeToRetry)

            // 3. A non-destructive upload interrupted by continued-processing expiration keeps its files
            // and goes on by itself on returning to foreground.
            let upload = app.context.transfers.upload([file], to: root, on: connection, baggage: [staging])
            background.left()
            background.continuedExpired()
            try await eventually("upload suspended") { !upload.isActive }
            try #require(!upload.isOver)
            #expect(FileManager.default.fileExists(atPath: file.path))
            let contents = try Data(contentsOf: file)
            background.cameBack()
            try await eventually("upload retried and finished", within: .seconds(15)) {
                upload.isOver && app.server.exists("big.bin")
            }
            #expect(upload.problems.isEmpty)
            #expect(try Data(contentsOf: app.server.files.appending(path: "big.bin")) == contents)
            try await eventually("the copy is gone") { !FileManager.default.fileExists(atPath: file.path) }
            // User-cancelled transfer is never auto-retryable.
            try contents.write(to: app.server.root.appending(path: "other.bin"))
            let other = app.server.root.appending(path: "other.bin")
            let cancelled = app.context.transfers.upload([other], to: root, on: connection)
            cancelled.cancel()
            try await eventually("cancelled ended") { !cancelled.isActive }
            #expect(!cancelled.isSafeToRetry)
        }
    }
}
