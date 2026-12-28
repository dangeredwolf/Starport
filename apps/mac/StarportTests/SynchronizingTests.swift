import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Synchronizing {
        @Test func foldersBecomeTheSame() async throws {
            let app = try await app(["there.txt": "theirs", "clash.txt": "their version"])
            let local = app.server.root.appending(path: "local")
            try FileManager.default.createDirectory(at: local, withIntermediateDirectories: true)
            for (name, text) in ["here.txt": "mine", "clash.txt": "mine"] {
                try text.write(to: local.appending(path: name), atomically: true, encoding: .utf8)
            }
            let session = try #require(app.browser.connection).session
            let folder = RemotePath(app.server.files.path)
            let storage = app.server.path("Syncs.db")
            let pair = SyncPair(
                storage: storage, first: .here(path: local.path),
                second: .there(session: session, folder: folder))
            let options = SyncOptions(mode: .both, conflicts: .leave, excludes: [], trustsSize: false)

            let plan = try await pair.compare(options: options, cancellation: Cancellation())
            #expect(plan.summary().conflicts == 1)
            let clash = try #require(plan.steps().firstIndex { $0.name == "clash.txt" })
            plan.resolve(step: UInt32(clash), keep: .first)
            let report = try await plan.apply(cancellation: Cancellation())

            #expect(report.copied == 3 && report.problems.isEmpty)
            #expect(try app.server.read("here.txt") == "mine")
            #expect(try app.server.read("clash.txt") == "mine")
            #expect(try String(contentsOf: local.appending(path: "there.txt"), encoding: .utf8) == "theirs")
            #expect(try await lastSyncedFolder(storage: storage, session: session, folder: folder) == local.path)
        }

        /// The sheet, and the folder on this Mac that it is about.
        private func present(_ app: TestApp, _ files: [String: String]) async throws -> (SyncSheetController, URL) {
            let local = app.server.root.appending(path: "local")
            try FileManager.default.createDirectory(at: local, withIntermediateDirectories: true)
            for (name, text) in files {
                try text.write(to: local.appending(path: name), atomically: true, encoding: .utf8)
            }
            app.controller.synchronize(nil)
            _ = try await app.sheet()
            let sheets = app.window.contentViewController?.presentedViewControllers ?? []
            let sheet = try #require(sheets.compactMap { $0 as? SyncSheetController }.first)
            #expect(!sheet.next.isEnabled)
            sheet.sync.folder = local
            sheet.optionsChanged()
            #expect(sheet.next.isEnabled)
            return (sheet, local)
        }

        private func lines(_ sheet: SyncSheetController) -> [String] {
            (0..<sheet.sync.lineCount).map { sheet.sync.line($0).name }
        }

        @Test func synchronizeWithSavedServer() async throws {
            let app = try await app(["source.txt": "source"])
            let backup = try await TestServer(isKnown: false)
            let config = app.server.path("ssh_config")
            let original = try String(contentsOfFile: config, encoding: .utf8)
            let extra = try String(contentsOfFile: backup.path("ssh_config"), encoding: .utf8)
                .replacingOccurrences(of: "Host test", with: "Host backup")
            try (original + "\n" + extra).write(toFile: config, atomically: true, encoding: .utf8)
            try backup.add("target/remote.txt", "remote")
            try app.context.servers.save(SavedServer(name: "Backup", host: "backup"))
            let (sheet, local) = try await present(app, ["local.txt": "local"])
            try await eventually("both listings load") {
                sheet.left.rows.map(\.name) == ["source.txt"] && sheet.right.rows.map(\.name) == ["local.txt"]
            }
            sheet.other.selectItem(withTitle: "Test Server")
            sheet.selectDestination()
            try await eventually("the same folder is blocked") { sheet.sync.destinationWarning != nil }
            #expect(!sheet.next.isEnabled)
            sheet.other.selectItem(withTitle: "Backup")
            sheet.selectDestination()
            #expect(!sheet.next.isEnabled)
            let window = try #require(sheet.view.window)
            try await eventually("the destination asks for trust") { window.attachedSheet != nil }
            let question = try #require(window.attachedSheet)
            try #require(question.all(NSButton.self).first { $0.title == "Trust and Connect" }).performClick(nil)
            try await eventually("the saved server opens") {
                sheet.next.isEnabled && sheet.right.rows.map(\.name) == ["target"]
            }
            let child = try #require(sheet.right.rows.first?.child)
            sheet.right.open(child)
            try await eventually("the selected folder opens") {
                sheet.next.isEnabled && sheet.right.rows.map(\.name) == ["remote.txt"]
            }
            sheet.next.performClick(nil)
            try await eventually("remote changes are ready") { sheet.sync.stage == .review }
            #expect(try !backup.exists("target/source.txt"))
            sheet.next.performClick(nil)
            try await eventually("both servers are updated") { sheet.sync.stage == .done }
            #expect(sheet.sync.outcome == .success)
            #expect(try backup.read("target/source.txt") == "source")
            #expect(try app.server.read("remote.txt") == "remote")
            #expect(!FileManager.default.fileExists(atPath: local.appending(path: "source.txt").path))
            try await app.press("Done")
        }

        @Test func minimizeToTransfers() async throws {
            let app = try await app(["source.txt": "source"])
            let (sheet, local) = try await present(app, [:])
            sheet.next.performClick(nil)
            try await eventually("ready to synchronize") { sheet.sync.stage == .review }
            let list = TransfersViewController(app: app.context) { app.controller.restoreSync($0) }
            let window = NSWindow(contentViewController: list)
            let table = try #require(window.all(NSTableView.self).first)
            sheet.sync.synchronize()
            #expect(sheet.next.title == "Minimize to Transfers")
            sheet.next.sendAction(sheet.next.action, to: sheet.next.target)
            #expect(app.context.backgroundSyncs.first === sheet.sync)
            #expect(table.numberOfRows == 1)
            _ = table.view(atColumn: 0, row: 0, makeIfNecessary: true)
            #expect(window.all(NSButton.self).contains { $0.toolTip == "Stop" })
            try await eventually("the browser is available") { app.window.attachedSheet == nil }
            try await eventually("the sync completes in Transfers") { sheet.sync.stage == .done }
            #expect(try String(contentsOf: local.appending(path: "source.txt"), encoding: .utf8) == "source")
            #expect(app.context.syncs.isEmpty && table.numberOfRows == 1)
            #expect(window.text.contains("Synchronized"))
            let show = try #require(window.all(NSButton.self).first { $0.toolTip == "Show Synchronization" })
            show.performClick(nil)
            let report = try await app.sheet()
            #expect(report.text.contains("Synchronized"))
            #expect(app.context.backgroundSyncs.isEmpty && table.numberOfRows == 0)
            try await app.press("Done")
        }

        @Test func changesAreReviewedFirst() async throws {
            let app = try await app(["there.txt": "theirs", "clash.txt": "their version", "unwanted.txt": ""])
            let (sheet, local) = try await present(app, ["here.txt": "mine", "clash.txt": "mine"])
            let sync = sheet.sync
            sheet.excludes.stringValue = "*.log, cache/"
            sheet.next.performClick(nil)
            try await eventually("there is something to review") { sync.stage == .review }
            #expect(sync.excludes == "*.log, cache/")
            #expect(try !app.server.exists("here.txt"))
            #expect(lines(sheet) == ["clash.txt", "here.txt", "there.txt", "unwanted.txt"])
            #expect(sync.detail.contains("1 file to Test Server") && sync.detail.contains("2 files to this Mac"))
            #expect(sync.detail.contains("1 file was changed on both sides"))

            func row(_ index: Int) throws -> SyncLineView {
                try #require(
                    sheet.table.view(atColumn: 0, row: index, makeIfNecessary: true) as? SyncLineView)
            }
            let clash = try row(0)
            #expect(clash.box.isHidden && clash.keep.indexOfSelectedItem == 0)
            clash.keep.selectItem(at: 2)
            clash.keep.sendAction(clash.keep.action, to: clash.keep.target)
            #expect(sync.line(0).detail.contains("Replace on Test Server"))
            try row(3).box.performClick(nil)
            #expect(sync.line(3).isOn == false)

            sheet.next.performClick(nil)
            try await eventually("they are the same") { sync.stage == .done }
            #expect(sync.outcome == .success && sync.title == "Synchronized")
            #expect(sync.detail == "3 files copied")
            #expect(try app.server.read("here.txt") == "mine" && app.server.read("clash.txt") == "mine")
            #expect(try String(contentsOf: local.appending(path: "there.txt"), encoding: .utf8) == "theirs")
            #expect(!FileManager.default.fileExists(atPath: local.appending(path: "unwanted.txt").path))
            #expect(app.context.syncs.isEmpty)
            try await app.press("Done")
            // The list has been told.
            try await eventually("the new file is listed") { app.rows.contains("here.txt") }

            app.controller.synchronize(nil)
            _ = try await app.sheet()
            let sheets = app.window.contentViewController?.presentedViewControllers ?? []
            let again = try #require(sheets.compactMap { $0 as? SyncSheetController }.last)
            try await eventually("the folder is suggested") { again.sync.folder?.path == local.path }
            try await app.press("Cancel")
        }

        @Test func deletingMostFilesTakesAnotherLook() async throws {
            let app = try await app(["a.txt": "", "b.txt": "", "c.txt": ""])
            let (sheet, _) = try await present(app, [:])
            sheet.mode.selectItem(at: 4)
            sheet.optionsChanged()
            #expect(!sheet.sync.canConflict)
            sheet.mode.selectItem(at: 3)
            sheet.optionsChanged()
            sheet.next.performClick(nil)
            // The first mode sends to the other side, where there is nothing to lose.
            try await eventually("there is something to review") { sheet.sync.stage == .review }
            #expect(sheet.sync.drasticSide == nil)
            sheet.back.performClick(nil)
            #expect(sheet.sync.stage == .setup)

            sheet.mode.selectItem(at: 4)
            sheet.optionsChanged()
            sheet.next.performClick(nil)
            try await eventually("there is something to review") { sheet.sync.stage == .review }
            #expect(sheet.sync.drasticSide == "Test Server")
            sheet.next.performClick(nil)
            let window = try #require(sheet.view.window)
            try await eventually("it asks") { window.attachedSheet != nil }
            let question = try #require(window.attachedSheet)
            #expect(question.text.contains("Delete most files on Test Server?"))
            try #require(question.all(NSButton.self).first { $0.title == "Cancel" }).performClick(nil)
            try await eventually("the question goes away") { window.attachedSheet == nil }
            #expect(sheet.sync.stage == .review)
            #expect(try app.server.exists("a.txt"))
            sheet.back.performClick(nil)
            try await app.press("Cancel")
        }

        @Test func sidesHaveNamesThatTellThemApart() async throws {
            let app = try await app("a.txt")
            let connection = try #require(app.browser.connection)
            let place = { SyncPlace(connection: connection, folder: RemotePath($0)) }
            let sync = FolderSync(
                place("/srv/www"), others: [place("/srv/backup"), place("/srv/backup/www")], app: app.context)
            #expect(sync.sideNames == ["Test Server", "this Mac"] && !sync.canCompare)
            sync.destination = .server(place("/srv"))
            #expect(!sync.canCompare)
            sync.destination = .server(place("/srv/www/subfolder"))
            #expect(!sync.canCompare)
            sync.destination = .server(sync.others[0])
            #expect(sync.sideNames == ["“www”", "“backup”"] && sync.canCompare)
            sync.destination = .server(sync.others[1])
            #expect(sync.sideNames == ["“/srv/www”", "“/srv/backup/www”"])
            #expect(sync.title(of: .mirror(to: .second)) == "Mirror to “/srv/backup/www”")
        }
    }
}
