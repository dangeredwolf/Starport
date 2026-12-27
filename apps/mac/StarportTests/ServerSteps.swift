import AppKit
import StarportCore
import Testing

@testable import Starport

/// What has to work on all servers, whatever they speak.
extension TestApp {
    func enter(secret: String) async throws {
        try await sheet().all(NSSecureTextField.self).first?.stringValue = secret
        try await press("Connect")
    }

    func trustCertificate() async throws {
        #expect(try await sheet().text.contains("cannot be verified"))
        try sheetButton("Always trust this certificate").performClick(nil)
        try await press("Connect Anyway")
    }

    /// Edits a file in another app, several times, and then while somebody else changes it as well.
    func edit(_ name: String, saving texts: [String], theirs: String, mine: String) async throws {
        let connection = try #require(browser.connection)
        try select(name)
        controller.openSelection(nil)
        try await eventually("it is opened") { launched.count == 1 }
        let file = launched[0].file
        #expect(try String(contentsOf: file, encoding: .utf8) == "hello")
        let path = try node(name).path
        for text in texts {
            let before = try await connection.session.version(path)
            try text.write(to: file, atomically: true, encoding: .utf8)
            try await eventually("it is uploaded") {
                context.edits.unsent.isEmpty ? try await connection.session.version(path) != before : false
            }
        }
        #expect(window.attachedSheet == nil)

        let other = server.root.appending(path: name)
        try theirs.write(to: other, atomically: true, encoding: .utf8)
        _ = try await connection.session.upload(local: other.path, folder: path.parent(), existing: .replace).run()
        try mine.write(to: file, atomically: true, encoding: .utf8)
        #expect(try await sheet().text.contains("was changed on the server"))
        try await press("Replace Theirs")
        try await eventually("it is uploaded") { context.edits.unsent.isEmpty }
    }

    /// Returns the folder that the selection is in then.
    func downloadSelection() async throws -> URL {
        let target = server.root.appending(path: "back")
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        files.downloadTargets(to: target)
        try await transfersEnd()
        return target
    }

    func delete(_ name: String) async throws {
        try select(name)
        controller.deleteSelection(nil)
        try await press("Delete")
        try await transfersEnd()
        try await eventually("it is gone") { !rows.contains(name) }
        #expect(context.transfers.transfers.flatMap(\.problems) == [])
    }

    /// For servers on which the top only has places for files, one of which is `files`: shares or buckets.
    /// Begins there, once signed in.
    func placesForFilesWork() async throws {
        // They are managed elsewhere.
        #expect(browser.folder == .root)
        #expect(rows.contains("files"))
        let local = server.root.appending(path: "folder")
        try FileManager.default.createDirectory(
            at: local.appending(path: "inner"), withIntermediateDirectories: true)
        try select("files")
        let forbidden = [
            #selector(BrowserWindowController.newFolder), #selector(BrowserWindowController.upload),
            #selector(BrowserWindowController.renameSelection),
            #selector(BrowserWindowController.deleteSelection),
        ]
        #expect(forbidden.allSatisfy { !controller.isPossible($0) })
        #expect(controller.isPossible(#selector(BrowserWindowController.download)))
        #expect(try drop(Drag([local as NSURL])) == [])

        browser.open(RemotePath("/files"))
        try await ready()
        #expect(controller.isPossible(#selector(BrowserWindowController.newFolder)))
        #expect(!controller.isPossible(#selector(BrowserWindowController.newSymlink)))
        let name = "app-\(UUID().uuidString.prefix(8))"
        let home = RemotePath("/files/\(name)")
        try await #require(browser.connection).session.makeFolder(home)
        browser.open(home)
        try await ready()
        #expect(rows == [])

        // More than one part on S3, and an empty folder.
        let data = Data((0..<20_000_000).map { UInt8(truncatingIfNeeded: $0 &* 7) })
        try data.write(to: local.appending(path: "data.bin"))
        try Data("hello".utf8).write(to: local.appending(path: "ünï cödé.txt"))
        try drop(Drag([local as NSURL]))
        try await transfersEnd()
        try await eventually("it shows up") { rows == ["folder"] }
        files.outline.expandItem(try node("folder"))
        try await eventually("it opens") { rows == ["folder", "  inner", "  data.bin", "  ünï cödé.txt"] }

        // Theirs has the same size as what was there.
        try await edit("ünï cödé.txt", saving: ["first", "again", "third"], theirs: "their", mine: "mine!")

        // On S3, folders do not exist as such, but can be renamed all the same.
        try select("folder")
        controller.renameSelection(nil)
        let editor = try #require(window.firstResponder as? NSTextView)
        editor.string = "renamed"
        window.makeFirstResponder(nil)
        try await eventually("it is renamed") { rows.contains("renamed") }

        try select("renamed")
        let copy = try await downloadSelection().appending(path: "renamed")
        #expect(try Data(contentsOf: copy.appending(path: "data.bin")) == data)
        #expect(try String(contentsOf: copy.appending(path: "ünï cödé.txt"), encoding: .utf8) == "mine!")
        #expect(FileManager.default.fileExists(atPath: copy.appending(path: "inner").path))

        browser.open(RemotePath("/files"))
        try await ready()
        try await delete(name)

        // Everything is known by now. This time right to where the files are.
        controller.disconnect(nil)
        saved.folder = "files"
        browser.open(saved)
        try await ready()
        #expect(browser.folder == RemotePath("/files"))
        #expect(window.attachedSheet == nil)
    }
}
