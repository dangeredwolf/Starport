import QuickLook
import StarportCore
import Testing
import UIKit

@testable import Starport

extension AppTests {
    @Suite struct Editing {
        private func edit(_ text: String = "before\n") async throws -> (TestApp, TextEditorViewController) {
            let server = try TestServer()
            try server.add("site.conf", text)
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.open(app.item("site.conf"))
            return (app, try await app.presented(TextEditorViewController.self))
        }

        /// As if it had been typed.
        private func type(_ text: String, into editor: TextEditorViewController) {
            editor.textView.text = text
            editor.textViewDidChange(editor.textView)
        }

        @Test func whatIsSavedGetsToTheServer() async throws {
            let (app, editor) = try await edit()
            #expect(editor.textView.text == "before\n")
            #expect(!editor.isEdited)
            type("after\n", into: editor)
            #expect(editor.isEdited)
            editor.saveText()
            try await eventually("it is saved") { !editor.isEdited }
            #expect(try app.server.read("site.conf") == "after\n")

            // And once more, starting from there.
            type("later\n", into: editor)
            editor.saveText()
            try await eventually("it is saved again") { !editor.isEdited }
            #expect(try app.server.read("site.conf") == "later\n")
        }

        @Test func changesByOthersAreNotOverwritten() async throws {
            let (app, editor) = try await edit()
            try app.server.add("site.conf", "changed by somebody else\n")
            type("mine\n", into: editor)
            editor.saveText()
            let question = try await app.question().question
            #expect(question.title == "“site.conf” was changed on the server")
            #expect(try app.server.read("site.conf") == "changed by somebody else\n")
            try await app.answer(0)
            try await eventually("it is saved") { !editor.isEdited }
            #expect(try app.server.read("site.conf") == "changed by somebody else\n")
            #expect(try app.server.read("site 2.conf") == "mine\n")
        }

        @Test func theirVersionCanBeReplaced() async throws {
            let (app, editor) = try await edit()
            try app.server.add("site.conf", "changed by somebody else\n")
            type("mine\n", into: editor)
            editor.saveText()
            try await app.answer(1)
            try await eventually("it is saved") { !editor.isEdited }
            #expect(try app.server.read("site.conf") == "mine\n")
            #expect(!app.server.exists("site 2.conf"))
        }

        @Test func unsavedTextSurvives() async throws {
            let (app, editor) = try await edit()
            type("unsaved\n", into: editor)
            NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
            editor.dismiss(animated: false)
            // Somebody else works on the same file while this one lies around.
            try app.server.add("site.conf", "changed by somebody else\n")

            try app.folder.open(app.item("site.conf"))
            let question = try await app.question().question
            #expect(question.title == "Unsaved changes")
            try await app.answer(0)
            let again = try await app.presented(TextEditorViewController.self)
            #expect(again !== editor)
            #expect(again.textView.text == "unsaved\n")
            #expect(again.isEdited)

            // It still knows what it was made from.
            again.saveText()
            try await app.answer(0)
            try await eventually("it is saved") { !again.isEdited }
            #expect(try app.server.read("site.conf") == "changed by somebody else\n")
            #expect(try app.server.read("site 2.conf") == "unsaved\n")
        }

        @Test func discardingADraftShowsWhatIsOnTheServer() async throws {
            let (app, editor) = try await edit()
            type("unsaved\n", into: editor)
            NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
            editor.dismiss(animated: false)
            try app.folder.open(app.item("site.conf"))
            try await app.answer(1)
            let again = try await app.presented(TextEditorViewController.self)
            try await eventually("it is as on the server") { again.textView.text == "before\n" && !again.isEdited }
        }

        @Test func picturesAreShownAndNotesOnThemSaved() async throws {
            let server = try TestServer()
            let picture = UIGraphicsImageRenderer(size: CGSize(width: 20, height: 20)).pngData {
                UIColor.red.setFill()
                $0.fill(CGRect(x: 0, y: 0, width: 20, height: 20))
            }
            try picture.write(to: server.files.appending(path: "red.png"))
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.open(app.item("red.png"))
            let viewer = try await app.presented(FileViewerController.self)
            let item = viewer.previewController(viewer, previewItemAt: 0)
            let local = try #require(item.previewItemURL ?? nil)
            #expect(try Data(contentsOf: local) == picture)

            // What Quick Look does when somebody has drawn on it.
            try Data("scribbles".utf8).write(to: local)
            viewer.previewController(viewer, didUpdateContentsOf: item)
            try await eventually("it is uploaded") {
                try Data(contentsOf: server.files.appending(path: "red.png")) == Data("scribbles".utf8)
            }
        }

        @Test func aDismissedViewerKeepsAnnotationsUntilExplicitlyDiscarded() async throws {
            let app = try await TestApp(TestServer())
            let path = RemotePath("/notes.pdf")
            let file = try RemoteFile(path, named: "notes.pdf", on: app.saved, app: app.context)
            file.resume(from: "original")
            let viewer = FileViewerController(file)
            let item = viewer.previewController(viewer, previewItemAt: 0)
            let changes = Data("signed".utf8)
            try changes.write(to: file.local)
            viewer.previewController(viewer, didUpdateContentsOf: item)
            await file.savingAnnotations?.value

            let reopened = try RemoteFile(path, named: "notes.pdf", on: app.saved, app: app.context)
            let pending = try #require(try reopened.annotations.annotation(for: path, on: app.saved))
            try reopened.restore(pending)
            #expect(try Data(contentsOf: reopened.local) == changes)
            #expect(reopened.version == "original")
            #expect(try await !FileViewerController.recover(reopened, from: UIViewController()))
            #expect(try reopened.annotations.annotation(for: path, on: app.saved) != nil)
            try reopened.annotations.removeAnnotations(for: path, on: app.saved)
            #expect(try reopened.annotations.annotation(for: path, on: app.saved) == nil)
        }

        @Test func pastedWindowsLineEndingsAreNotDoubled() {
            var file = TextFile(Data("one\r\n".utf8))
            file.text += "two\r\nthree\n"
            #expect(file.data == Data("one\r\ntwo\r\nthree\r\n".utf8))
        }

        @Test func newTextFilesOpenRightAway() async throws {
            let server = try TestServer()
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.newTextFile()
            try await app.press("Create", text: "todo.txt")
            let editor = try await app.presented(TextEditorViewController.self)
            #expect(try server.read("todo.txt") == "")
            type("milk\n", into: editor)
            editor.saveText()
            try await eventually("it is saved") { try server.read("todo.txt") == "milk\n" }
            try await eventually("it is in the list") { try app.names == ["todo.txt"] }
        }

        @Test func typingDuringSaveKeepsNewerEditsAndDraft() async throws {
            let (app, editor) = try await edit("before\n")
            try app.server.add("site.conf", "changed by somebody else\n")
            type("v1\n", into: editor)
            editor.saveText()
            _ = try await app.question()
            type("v2\n", into: editor)
            NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
            try await app.answer(1)
            try await eventually("v1 reached the server") { try app.server.read("site.conf") == "v1\n" }
            try await Task.sleep(for: .milliseconds(100))
            #expect(editor.isEdited)
            let drafts = Drafts(folder: app.context.folder.appending(path: "Drafts"))
            let path = RemotePath(app.server.files.appending(path: "site.conf").path)
            let draft = try #require(drafts.draft(for: path, on: app.saved))
            #expect(draft.file.text == "v2\n")
        }

        /// Connections to the same address that are not the same.
        private nonisolated static let siblings: [[SavedServer]] = [
            [nil, "key-1", "key-2"].map { SavedServer(host: "example.com", user: "me", sshKey: $0) },
            [nil, "eu-west-1", "us-east-1"].map {
                SavedServer(kind: .s3, host: "store.example.com", user: "me", region: $0)
            },
        ]

        private func draft(_ text: String, on server: SavedServer, at path: RemotePath) -> Draft {
            Draft(server: server, path: path.bytes, version: nil, file: TextFile(Data(text.utf8)), date: .now)
        }

        @Test(arguments: siblings) func draftsOfOtherConnectionsAreLeftAlone(servers: [SavedServer]) throws {
            let folder = FileManager.default.temporaryDirectory.appending(path: "drafts-\(UUID().uuidString)")
            defer { try? FileManager.default.removeItem(at: folder) }
            let drafts = Drafts(folder: folder)
            let path = RemotePath("/site.conf")
            for (index, server) in servers.enumerated() {
                try drafts.keep(draft("\(index)", on: server, at: path))
            }
            for (index, server) in servers.enumerated() {
                #expect(drafts.draft(for: path, on: server)?.file.text == "\(index)")
            }
            drafts.remove(for: path, on: servers[1])
            #expect(servers.map { drafts.draft(for: path, on: $0)?.file.text } == ["0", nil, "2"])
            drafts.remove(for: path, on: servers[0])
            #expect(servers.map { drafts.draft(for: path, on: $0)?.file.text } == [nil, nil, "2"])
        }

        @Test func newAndExistingDraftsStayOutOfBackups() throws {
            let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
            defer { try? FileManager.default.removeItem(at: root) }
            let folder = root.appending(path: "Drafts")
            let path = RemotePath("/site.conf")
            let server = SavedServer(host: "example.com", user: "me")
            let drafts = Drafts(folder: folder)
            try drafts.keep(draft("mine", on: server, at: path))
            func excluded() throws -> Bool {
                let directory = URL(filePath: folder.path)
                return try directory.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true
            }
            #expect(try excluded())

            // Simulate a directory written before drafts were excluded.
            var existing = folder
            var values = URLResourceValues()
            values.isExcludedFromBackup = false
            try existing.setResourceValues(values)
            #expect(try !excluded())
            _ = AppContext(folder: root, secrets: MemorySecrets(), keys: MemoryKeys(), dialogs: SilentDialogs())
            #expect(try excluded())
            #expect(drafts.draft(for: path, on: server)?.file.text == "mine")
        }

        @Test func damagedDraftsAreKept() throws {
            let folder = FileManager.default.temporaryDirectory.appending(path: "drafts-\(UUID().uuidString)")
            defer { try? FileManager.default.removeItem(at: folder) }
            let drafts = Drafts(folder: folder)
            let (path, server) = (RemotePath("/site.conf"), SavedServer(name: "Web", host: "example.com", user: "me"))
            try drafts.keep(draft("mine", on: server, at: path))
            let files = { try FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil) }
            try Data("{\"text".utf8).write(to: try #require(try files().first))
            #expect(drafts.draft(for: path, on: server) == nil)
            try drafts.keep(draft("newer", on: server, at: path))
            #expect(drafts.draft(for: path, on: server)?.file.text == "newer")
            let damaged = try #require(try files().first { $0.lastPathComponent.contains("damaged") })
            #expect(try Data(contentsOf: damaged) == Data("{\"text".utf8))
        }

        @Test func cancellingConflictDoesNotSilentlyOverwriteOrRecreate() async throws {
            let (app, editor) = try await edit("before\n")
            func cancelSave() async throws {
                try await app.answer(nil)
                try await eventually("Save is enabled again") {
                    editor.navigationItem.rightBarButtonItems?.first?.isEnabled == true
                }
            }
            try app.server.add("site.conf", "changed by somebody else\n")
            type("mine\n", into: editor)

            editor.saveText()
            let first = try await app.question().question
            #expect(first.title == "“site.conf” was changed on the server")
            try await cancelSave()
            #expect(try app.server.read("site.conf") == "changed by somebody else\n")

            // Saving again must still report the conflict rather than overwriting theirs.
            editor.saveText()
            let second = try await app.question().question
            #expect(second.title == "“site.conf” was changed on the server")
            try await cancelSave()
            #expect(try app.server.read("site.conf") == "changed by somebody else\n")

            // Same when the file was deleted on the server.
            try FileManager.default.removeItem(at: app.server.files.appending(path: "site.conf"))
            editor.saveText()
            let deletedFirst = try await app.question().question
            #expect(deletedFirst.title == "“site.conf” is no longer on the server")
            try await cancelSave()
            #expect(!app.server.exists("site.conf"))

            editor.saveText()
            let deletedSecond = try await app.question().question
            #expect(deletedSecond.title == "“site.conf” is no longer on the server")
            try await cancelSave()
            #expect(!app.server.exists("site.conf"))
        }

        @Test func creatingTextFileWithHiddenExistingNameDoesNotOverwrite() async throws {
            let server = try TestServer()
            try server.add(".existing.txt", "keep me\n")
            let app = try await TestApp(server)
            try await app.open("")
            #expect(try app.names.isEmpty)

            try app.folder.newTextFile()
            try await app.press("Create", text: ".existing.txt")
            let alert = try await app.presented(UIAlertController.self)
            #expect(alert.title == "Couldn't create the file")
            #expect(try server.read(".existing.txt") == "keep me\n")
        }

        @Test func filesNamedIncomingAndOutgoingCanBeOpenedAndSaved() async throws {
            let server = try TestServer()
            try server.add(".incoming", "in-before\n")
            try server.add(".outgoing", "out-before\n")
            let app = try await TestApp(server)
            Preferences.showsHiddenFiles = true
            try await app.open("")

            for (name, after) in [(".incoming", "in-after\n"), (".outgoing", "out-after\n")] {
                try app.folder.open(app.item(name))
                let editor = try await app.presented(TextEditorViewController.self)
                type(after, into: editor)
                editor.saveText()
                try await eventually("\(name) is saved") { !editor.isEdited }
                #expect(try server.read(name) == after)
                editor.dismiss(animated: false)
                try await eventually("editor dismissed") { app.main.presentedViewController == nil }
            }
        }
    }
}
