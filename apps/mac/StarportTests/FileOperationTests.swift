import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct FileOperations {
        /// Something on this Mac to upload.
        private func local(_ app: TestApp, _ name: String, _ contents: String) throws -> URL {
            let file = app.server.root.appending(path: "local/\(name)")
            try FileManager.default.createDirectory(
                at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try contents.write(to: file, atomically: true, encoding: .utf8)
            return file
        }

        // MARK: Into Starport

        @Test func droppedFilesAreUploaded() async throws {
            let app = try await app(["folder/x": "", "a.txt": ""])
            let file = try local(app, "new.txt", "hello")
            _ = try local(app, "site/css/main.css", "body{}")
            let site = app.server.root.appending(path: "local/site")

            #expect(try app.drop(Drag([file as NSURL, site as NSURL])) == .copy)
            try await app.transfersEnd()
            try await eventually("they show up") { app.rows == ["folder", "site", "a.txt", "new.txt"] }
            #expect(try app.server.read("new.txt") == "hello")
            #expect(try app.server.read("site/css/main.css") == "body{}")

            #expect(try app.drop(Drag([file as NSURL]), on: "folder") == .copy)
            try await app.transfersEnd()
            #expect(try app.server.read("folder/new.txt") == "hello")
            #expect(app.context.transfers.transfers.allSatisfy { $0.problems.isEmpty })
        }

        @Test func existingFilesAreNeverReplacedWithoutAsking() async throws {
            let app = try await app(["a.txt": "theirs", "b.txt": "theirs", "c.txt": "theirs"])
            let files = try ["a.txt", "b.txt", "c.txt"].map { try local(app, $0, "mine") as NSURL }

            try app.drop(Drag([files[0]]))
            #expect(try await app.sheet().text.contains("“a.txt” already exists in “files”"))
            try await app.press("Cancel")
            try await app.transfersEnd()
            #expect(try app.server.read("a.txt") == "theirs")

            try app.drop(Drag([files[0]]))
            try await app.press("Keep Both")
            try await app.transfersEnd()
            #expect(try app.server.read("a.txt") == "theirs")
            #expect(try app.server.read("a 2.txt") == "mine")

            // One answer for everything.
            try app.drop(Drag(files))
            let sheet = try await app.sheet()
            sheet.all(NSButton.self).first { $0.title == "Apply to all conflicts" }?.performClick(nil)
            try await app.press("Replace")
            try await app.transfersEnd()
            #expect(app.window.attachedSheet == nil)
            for name in ["a.txt", "b.txt", "c.txt"] { #expect(try app.server.read(name) == "mine") }
        }

        @Test func draggingWithinTheListMoves() async throws {
            let app = try await app(["folder/inner/x": "", "a.txt": "1", "b.txt": "2"])
            let writers = try app.pickUp("a.txt", "b.txt")
            let drag = Drag(writers, from: app.files.outline)
            #expect(try app.drop(drag) == [])  // They are there already.
            #expect(try app.drop(drag, on: "folder") == .move)
            try await eventually("they are gone from here") { app.rows == ["folder"] }
            #expect(try app.server.read("folder/a.txt") == "1")
            #expect(app.context.transfers.transfers.isEmpty)

            // A folder does not fit into itself.
            app.files.outline.expandItem(try app.node("folder"))
            try await eventually("it opens") { app.rows.count == 4 }
            let folder = Drag(try app.pickUp("folder"), from: app.files.outline)
            #expect(try app.drop(folder, on: "inner") == [])
        }

        @Test func whatIsInsideOfADraggedFolderMovesWithIt() async throws {
            let app = try await app(["folder/x.txt": "1", "other/y": "", "z.txt": "2"])
            app.files.outline.expandItem(try app.node("folder"))
            try await eventually("it opens") { app.rows.count == 4 }
            // In either order.
            let drag = Drag(try app.pickUp("x.txt", "folder", "z.txt"), from: app.files.outline)
            #expect(app.files.dragged.map(\.item.name) == ["folder", "z.txt"])
            #expect(try app.drop(drag, on: "other") == .move)
            try await eventually("they are gone from here") { app.rows == ["other"] }
            #expect(try app.server.read("other/folder/x.txt") == "1")
            #expect(try app.server.read("other/z.txt") == "2")
            #expect(!app.server.exists("other/x.txt"))
        }

        /// Other apps get everything that there is a writer for.
        @Test func whatIsInsideOfADraggedFolderIsNotOfferedTwice() async throws {
            let app = try await app(["folder/x.txt": "1", "z.txt": "2"])
            app.files.outline.expandItem(try app.node("folder"))
            try await eventually("it opens") { app.rows.count == 3 }
            try app.select("folder", "x.txt", "z.txt")
            #expect(try app.pickUp("folder", "x.txt", "z.txt").count == 2)
            // On its own, or without the folder being selected.
            try app.select("folder")
            #expect(try app.pickUp("x.txt").count == 1)
            try app.select("x.txt", "z.txt")
            #expect(try app.pickUp("x.txt", "z.txt").count == 2)
        }

        @Test func movingNeverReplaces() async throws {
            let app = try await app(["folder/a.txt": "old", "a.txt": "new"])
            let drag = Drag(try app.pickUp("a.txt"), from: app.files.outline)
            try app.drop(drag, on: "folder")
            #expect(try await app.sheet().text.contains("already exists"))
            try await app.press("OK")
            #expect(try app.server.read("folder/a.txt") == "old")
            #expect(try app.server.read("a.txt") == "new")
        }

        @Test func draggingToAnotherServerCopies() async throws {
            let app = try await app(["here/a.txt": "1", "here/b.txt": "2", "there/folder/x": ""])
            try await app.open("here")
            var other = app.saved
            other.id = UUID()
            other.name = "Other Server"
            try app.context.servers.save(other)
            let window = BrowserWindowController(app: app.context)
            window.window?.orderBack(nil)
            defer { window.close() }
            window.browser.open(other, folder: RemotePath(app.server.files.appending(path: "there").path))
            try await eventually("the other folder is shown") { window.files.outline.numberOfRows == 1 }

            #expect(try app.drop(Drag(try app.pickUp("a.txt"), from: app.files.outline), in: window) == .copy)
            try await app.transfersEnd()
            #expect(try app.server.read("there/a.txt") == "1" && app.server.exists("here/a.txt"))
            try await eventually("it shows up") { window.files.outline.numberOfRows == 2 }

            // With ⌘ held down.
            let drag = Drag(try app.pickUp("b.txt"), from: app.files.outline)
            drag.draggingSourceOperationMask = .generic
            #expect(try app.drop(drag, in: window) == .generic)
            try await eventually("it is gone from here") { app.rows == ["a.txt"] }
            #expect(try app.server.read("there/b.txt") == "2")
            #expect(app.context.transfers.transfers.map(\.direction) == [.move, .copy])
        }

        // MARK: Out of Starport

        /// Does what Finder does with files dropped on it. The system's own way of asking for them
        /// works only while the mouse is dragging something.
        private func receive(
            _ writers: [any NSPasteboardWriting], from app: TestApp, in folder: URL
        ) async throws -> [(any Error)?] {
            let pasteboard = NSPasteboard.withUniqueName()
            #expect(pasteboard.writeObjects(writers))
            let receivers = pasteboard.readObjects(forClasses: [NSFilePromiseReceiver.self])
            #expect(receivers?.count == writers.count)
            let results = Results()
            for case let provider as NSFilePromiseProvider in writers {
                let name = app.files.filePromiseProvider(provider, fileNameForType: provider.fileType)
                app.files.filePromiseProvider(provider, writePromiseTo: folder.appending(path: name)) {
                    results.all.append($0)
                }
            }
            try await eventually("everything arrives", within: .seconds(20)) { results.all.count == writers.count }
            return results.all
        }

        private final class Results {
            var all: [(any Error)?] = []
        }

        @Test func filesCanBeDraggedToFinder() async throws {
            let app = try await app(["a.txt": "hello", "site/css/main.css": "body{}"])
            let target = app.server.root.appending(path: "desktop")
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
            let errors = try await receive(try app.pickUp("a.txt", "site"), from: app, in: target)
            #expect(errors.allSatisfy { $0 == nil })
            #expect(try String(contentsOf: target.appending(path: "a.txt"), encoding: .utf8) == "hello")
            #expect(try String(contentsOf: target.appending(path: "site/css/main.css"), encoding: .utf8) == "body{}")
            // Dragged together, shown together.
            #expect(app.context.transfers.transfers.map(\.items.count) == [2])

            // Something of that name is there by now, which is not to be lost.
            try app.server.add("a.txt", "newer")
            let again = Task { try await receive(try app.pickUp("a.txt"), from: app, in: target) }
            #expect(try await app.sheet().text.contains("“a.txt” already exists in “desktop”"))
            try await app.press("Cancel")
            let refusal = try await again.value
            #expect(refusal.count == 1 && refusal[0] != nil)
            #expect(try String(contentsOf: target.appending(path: "a.txt"), encoding: .utf8) == "hello")
        }

        @Test func downloadsGoWhereTheyAreTold() async throws {
            let app = try await app(["a.txt": "hello", "gone.txt": "", "folder/b.txt": "b"])
            let target = app.server.root.appending(path: "downloads")
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
            try "mine".write(to: target.appending(path: "a.txt"), atomically: true, encoding: .utf8)

            try app.select("a.txt")
            app.files.downloadTargets(to: target)
            try await app.press("Keep Both")
            try await app.transfersEnd()
            #expect(try String(contentsOf: target.appending(path: "a.txt"), encoding: .utf8) == "mine")
            #expect(try String(contentsOf: target.appending(path: "a 2.txt"), encoding: .utf8) == "hello")

            // What goes wrong is said, and can be tried again.
            try app.select("gone.txt", "folder")
            try FileManager.default.removeItem(at: app.server.files.appending(path: "gone.txt"))
            app.files.downloadTargets(to: target)
            try await app.transfersEnd()
            let transfer = try #require(app.context.transfers.transfers.first)
            #expect(transfer.problems.count == 1)
            #expect(transfer.problems[0].contains("no such file"))
            #expect(transfer.canRetry)
            #expect(TransferStatus(transfer).title == "Downloaded 2 items, with problems")
            #expect(!transfer.hasFailed)
            try app.server.add("gone.txt", "back")
            app.context.transfers.retry(transfer)
            try await app.transfersEnd()
            #expect(transfer.problems.isEmpty)
            #expect(try String(contentsOf: target.appending(path: "gone.txt"), encoding: .utf8) == "back")
        }

        @Test func whatFailedEntirelyIsNotCalledDone() async throws {
            let app = try await app(["gone.txt": ""])
            try app.select("gone.txt")
            try FileManager.default.removeItem(at: app.server.files.appending(path: "gone.txt"))
            app.files.downloadTargets(to: app.server.root)
            try await app.transfersEnd()
            let transfer = try #require(app.context.transfers.transfers.first)
            #expect(TransferStatus(transfer).title == "Couldn't download “gone.txt”")
        }

        // MARK: Changes on the server

        @Test func deletingAsksFirst() async throws {
            let app = try await app(["folder/inner/x": "", "a.txt": "", "b.txt": ""])
            try app.select("folder", "a.txt")
            app.controller.deleteSelection(nil)
            #expect(try await app.sheet().text.contains("Delete 2 items from “Test Server”?"))
            try await app.press("Cancel")
            #expect(app.server.exists("folder/inner/x"))

            app.controller.deleteSelection(nil)
            try await app.press("Delete")
            try await app.transfersEnd()
            try await eventually("they are gone") { app.rows == ["b.txt"] }
            #expect(!app.server.exists("folder"))
        }

        /// Not even its owner may change or delete it.
        private func lock(_ isLocked: Bool, _ name: String, on server: TestServer) throws {
            try FileManager.default.setAttributes(
                [.immutable: isLocked], ofItemAtPath: server.files.appending(path: name).path)
        }

        @Test func sudoIsOfferedForWhatCannotBeDeleted() async throws {
            let app = try await app(["a.txt": "a", "b.txt": "b"])
            try lock(true, "a.txt", on: app.server)
            defer { try? lock(false, "a.txt", on: app.server) }
            try app.select("a.txt", "b.txt")
            app.controller.deleteSelection(nil)
            try await app.press("Delete")
            try await eventually("sudo is offered") {
                app.window.attachedSheet?.text.contains("Enter Sudo Mode") == true
            }
            #expect(try await app.sheet().text.contains("Deleting “a.txt” requires elevated permissions"))
            try await app.press("Cancel")
            #expect(app.server.exists("a.txt") && !app.server.exists("b.txt"))

            // It can still be done later.
            let transfer = try #require(app.context.transfers.transfers.first)
            #expect(transfer.denied.map(\.name) == ["a.txt"])
            let labels = Activity(transfer, in: app.context.transfers).actions.map(\.label)
            #expect(labels.contains("Enter Sudo Mode"))
        }

        @Test func sudoIsOfferedForPermissionsThatCannotBeChanged() async throws {
            let app = try await app(["a.txt": "a"])
            try app.server.allow(0o644, "a.txt")
            try lock(true, "a.txt", on: app.server)
            defer { try? lock(false, "a.txt", on: app.server) }
            try app.select("a.txt")
            app.controller.showInfo(nil)
            let octal = try #require(try await app.sheet().all(NSTextField.self).first { $0.isEditable })
            octal.stringValue = "600"
            octal.delegate?.controlTextDidChange?(
                Notification(name: NSControl.textDidChangeNotification, object: octal))
            try await app.press("Apply")
            try await eventually("sudo is offered") {
                app.window.attachedSheet?.text.contains("Enter Sudo Mode") == true
            }
            #expect(try await app.sheet().text.contains("Changing the permissions of “a.txt” requires elevated permissions"))
            try await app.press("Cancel")
            #expect(try app.server.mode("a.txt") == 0o644)
        }

        @Test func newFoldersAreReadyToBeNamed() async throws {
            let app = try await app(["untitled folder/x": ""])
            app.controller.newFolder(nil)
            try await eventually("its name can be edited") { app.window.firstResponder is NSTextView }
            #expect(app.rows == ["untitled folder", "untitled folder 2"])
            let editor = try #require(app.window.firstResponder as? NSTextView)
            #expect(editor.string == "untitled folder 2")
            editor.insertText("Photos", replacementRange: NSRange(location: 0, length: 17))
            app.window.makeFirstResponder(nil)
            try await eventually("it has its name") { app.rows == ["Photos", "untitled folder"] }
            #expect(app.server.exists("Photos"))
            #expect(app.files.selection.map(\.item.name) == ["Photos"])
        }

        @Test func newFoldersShowUpInOtherWindows() async throws {
            let app = try await app(["a.txt": ""])
            let other = BrowserWindowController(app: app.context)
            other.window?.orderBack(nil)
            defer { other.close() }
            other.browser.open(app.saved)
            try await eventually("the other window shows the folder") { other.files.outline.numberOfRows == 1 }

            app.controller.newFolder(nil)
            try await eventually("its name can be edited") { app.window.firstResponder is NSTextView }
            try await eventually("it shows up there") { other.files.outline.numberOfRows == 2 }
            try await app.ready()
            let editor = try #require(app.window.firstResponder as? NSTextView, "the update must not end that")
            // Renaming it would have been another reason to look.
            editor.doCommand(by: #selector(NSResponder.cancelOperation))
            #expect(!(app.window.firstResponder is NSTextView))
            #expect(app.rows.contains("untitled folder"))
        }

        @Test func refreshingCopesWithANameBeingEdited() async throws {
            let app = try await app(["a.txt": ""])
            app.controller.newFolder(nil)
            try await eventually("its name can be edited") { app.window.firstResponder is NSTextView }
            for name in ["b.txt", "c.txt"] {
                try app.server.add(name)
                app.controller.refresh(nil)
                try await eventually("“\(name)” is shown") { app.rows.contains(name) }
            }
            #expect(app.rows.count == 4)
        }

        @Test func newSymbolicLink() async throws {
            let app = try await app(["folder/file": "hello"])
            #expect(app.controller.isPossible(#selector(BrowserWindowController.newSymlink)))
            app.controller.newSymlink(nil)
            let fields = try await app.sheet().all(NSTextField.self)
            let name = try #require(fields.first { $0.placeholderString == "Name" })
            let target = try #require(fields.first { $0.placeholderString == "Target path" })
            name.stringValue = "link"
            target.stringValue = "folder/file"
            try await app.press("Create")
            try await eventually("the link appears") { app.rows == ["folder", "link"] }
            #expect(try app.node("link").item.kind == .symlink)
            #expect(try app.server.read("link") == "hello")
        }

        @Test func showOriginalOfSymbolicLink() async throws {
            let app = try await app(["nested/real.txt": "hello", "same.txt": "same"])
            let home = try #require(app.browser.folder)
            let fm = FileManager.default
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "to-nested").path, withDestinationPath: "nested/real.txt")
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "to-same").path, withDestinationPath: "same.txt")
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "to-folder").path, withDestinationPath: "nested")
            try fm.createSymbolicLink(
                atPath: app.server.files.appending(path: "broken").path, withDestinationPath: "nested/missing.txt")
            app.controller.refresh(nil)
            try await eventually("the links appear") { app.rows.contains("to-nested") }

            let contextItem = try #require(
                app.files.outline.menu?.items.first { $0.action == #selector(BrowserWindowController.showOriginal) })

            // Hidden in the context menu and disabled for regular files and folders.
            try app.select("same.txt")
            #expect(!app.controller.validateMenuItem(contextItem) && contextItem.isHidden)
            try app.select("nested")
            #expect(!app.controller.validateMenuItem(contextItem) && contextItem.isHidden)
            try app.select("to-nested", "to-same")
            #expect(!app.controller.validateMenuItem(contextItem) && contextItem.isHidden)

            // Same folder: moves selection to the original file.
            try app.select("to-same")
            #expect(app.controller.validateMenuItem(contextItem) && !contextItem.isHidden)
            app.controller.showOriginal(nil)
            try await eventually("the original in the same folder is selected") {
                app.files.selection.map(\.item.name) == ["same.txt"]
            }
            #expect(app.browser.folder == home)

            // Another folder: navigates there and selects the original file.
            try app.select("to-nested")
            app.controller.showOriginal(nil)
            try await eventually("navigates to the original's folder and selects it") {
                app.browser.folder == home.child(name: Data("nested".utf8))
                    && app.files.selection.map(\.item.name) == ["real.txt"]
            }

            // Going back returns to the folder with the links.
            app.controller.goBack(nil)
            try await app.ready()
            #expect(app.browser.folder == home)

            // Symlink to a folder: selects the target folder in its parent.
            try app.select("to-folder")
            app.controller.showOriginal(nil)
            try await eventually("the target folder is selected") {
                app.files.selection.map(\.item.name) == ["nested"]
            }

            // Broken symlink: reports an error and stays in place.
            try app.select("broken")
            app.controller.showOriginal(nil)
            let sheet = try await app.sheet()
            #expect(sheet.text.contains("Couldn't show the original of “broken”"))
            try await app.press("OK")
            #expect(app.browser.folder == home)
        }

        @Test func permissionsCanBeChanged() async throws {
            let app = try await app(["a.txt": "a", "b.sh": "b"])
            try app.server.allow(0o644, "a.txt")
            try app.server.allow(0o755, "b.sh")
            // What is edited are the permissions that are shown.
            app.controller.refresh(nil)
            try await eventually("they are shown") { try app.node("b.sh").item.permissions == "rwxr-xr-x" }
            func box(_ name: String, in sheet: NSWindow) throws -> NSButton {
                try #require(sheet.all(NSButton.self).first { $0.accessibilityLabel() == name })
            }

            try app.select("a.txt", "b.sh")
            app.controller.showInfo(nil)
            var sheet = try await app.sheet()
            #expect(sheet.text.contains("2 items Info"))
            #expect(try box("Owner: Read", in: sheet).state == .on)
            #expect(try box("Group: Write", in: sheet).state == .off)
            #expect(try box("Owner: Execute", in: sheet).state == .mixed)
            try box("Group: Write", in: sheet).performClick(nil)
            try await app.press("Apply")
            try await eventually("both are changed, and still differ") {
                try app.server.mode("a.txt") == 0o664 && app.server.mode("b.sh") == 0o775
            }
            try await eventually("they are shown") { try app.node("a.txt").item.permissions == "rw-rw-r--" }

            try app.select("a.txt")
            app.controller.showInfo(nil)
            sheet = try await app.sheet()
            let octal = try #require(sheet.all(NSTextField.self).first { $0.isEditable })
            #expect(octal.stringValue == "664")
            sheet.makeFirstResponder(octal)
            let editor = try #require(octal.currentEditor() as? NSTextView)
            editor.insertText("60", replacementRange: NSRange(location: 0, length: 3))
            #expect(try !app.sheetButton("Apply").isEnabled)
            editor.insertText("0", replacementRange: NSRange(location: 2, length: 0))
            #expect(try box("Group: Read", in: sheet).state == .off)
            try await app.press("Apply")
            try await eventually("it is changed") { try app.server.mode("a.txt") == 0o600 }
        }

        @Test func infoAddsUpWhatIsInFolders() async throws {
            let app = try await app(["a.txt": "12345", "folder/b": "bb", "folder/inner/c": "c"])
            try app.select("folder")
            app.controller.showInfo(nil)
            let sheet = try await app.sheet()
            #expect(sheet.text.contains("“folder” Info"))
            try await eventually("all of it is added up") {
                sheet.text.contains("3 bytes") && sheet.text.contains("2 files, 1 folder")
            }
            try await app.press("Cancel")

            try app.select("a.txt", "folder")
            app.controller.showInfo(nil)
            let both = try await app.sheet()
            try await eventually("all of it is added up") {
                both.text.contains("8 bytes") && both.text.contains("3 files, 2 folders")
            }
            try await app.press("Cancel")
        }

        @Test func renaming() async throws {
            let app = try await app(["a.txt": "a", "b.txt": "b"])
            func rename(_ name: String, to new: String) async throws {
                try app.select(name)
                app.controller.renameSelection(nil)
                let editor = try #require(app.window.firstResponder as? NSTextView)
                // Only the part before the extension is selected.
                #expect(editor.selectedRange() == NSRange(location: 0, length: 1))
                editor.string = new
                app.window.makeFirstResponder(nil)
            }
            try await rename("a.txt", to: "b.txt")
            #expect(try await app.sheet().text.contains("already exists"))
            try await app.press("OK")
            #expect(app.rows == ["a.txt", "b.txt"])

            try await rename("a.txt", to: "bad/name")
            #expect(try await app.sheet().text.contains("cannot be empty"))
            try await app.press("OK")

            try await rename("a.txt", to: "c.txt")
            try await eventually("it has the new name") { app.rows == ["b.txt", "c.txt"] }
            #expect(try app.server.read("c.txt") == "a")
        }
    }
}
