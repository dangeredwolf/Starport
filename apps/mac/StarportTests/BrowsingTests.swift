import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Browsing {
        @Test func theTitleLeadsToEnclosingFolders() async throws {
            let server = try await TestServer()
            try server.add("one/two/x")
            let app = try TestApp(server)
            #expect(app.window.representedURL == nil)
            try await app.open("one/two")
            #expect(app.window.representedURL != nil)

            let menu = NSMenu()
            #expect(app.controller.window(app.window, shouldPopUpDocumentPathMenu: menu))
            #expect(menu.items.prefix(3).map(\.title) == ["two", "one", "files"])
            #expect(menu.items.last?.title == "Test Server")
            menu.performActionForItem(at: 1)
            try await app.ready()
            #expect(app.rows == ["two"])
            #expect(app.browser.canGoBack)

            app.controller.disconnect(nil)
            #expect(app.window.representedURL == nil)
        }

        @Test func goingPlacesAndBack() async throws {
            let app = try await app("a.txt", "one/two/three.txt")
            let home = try #require(app.browser.folder)
            app.files.onOpenFolder(try app.node("one").path)
            try await app.ready()
            #expect(app.rows == ["two"])
            app.files.onOpenFolder(try app.node("two").path)
            try await app.ready()
            #expect(app.rows == ["three.txt"])
            #expect(app.window.title == "two")

            app.controller.goUp(nil)
            try await app.ready()
            #expect(app.files.selection.map(\.item.name) == ["two"])
            app.controller.goBack(nil)
            app.controller.goBack(nil)
            app.controller.goBack(nil)
            try await app.ready()
            #expect(app.browser.folder == home)
            #expect(app.files.selection.map(\.item.name) == ["one"])
            #expect(!app.browser.canGoBack)
            app.controller.goForward(nil)
            try await app.ready()
            #expect(app.window.title == "one")
            app.controller.goHome(nil)
            try await app.ready()
            #expect(app.browser.folder == home)
            #expect(!app.browser.canGoForward)
        }

        @Test func pinnedFoldersAreInTheSidebar() async throws {
            let app = try await app("one/two/x", "three/y")
            let home = try #require(app.browser.folder)
            let sidebar = try #require(
                app.window.all(NSOutlineView.self).first { $0.accessibilityLabel() == "Servers" })
            var names: [String] {
                (1..<sidebar.numberOfRows).compactMap { row in
                    (sidebar.view(atColumn: 0, row: row, makeIfNecessary: true) as? NSTableCellView)?
                        .textField?.stringValue
                }
            }
            let item = NSMenuItem(title: "", action: #selector(BrowserWindowController.togglePin), keyEquivalent: "")
            #expect(names == ["Test Server"])

            try app.select("one", "three")
            #expect(app.controller.validateMenuItem(item) && item.title == "Pin to Sidebar")
            app.controller.togglePin(nil)
            #expect(names == ["Test Server", "one", "three"])
            #expect(sidebar.selectedRow == 1)

            sidebar.selectRowIndexes([2], byExtendingSelection: false)
            try await app.ready()
            #expect(app.rows == ["two"])
            #expect(sidebar.selectedRow == 2)
            // The one that is shown, as nothing is selected.
            #expect(app.controller.validateMenuItem(item) && item.title == "Unpin from Sidebar")
            app.files.onOpenFolder(try app.node("two").path)
            try await app.ready()
            #expect(sidebar.selectedRow == 1, "it is not pinned, so its server is marked")

            // They stay with what they stand for.
            let connection = try #require(app.browser.connection)
            try await connection.session.rename(
                home.child(name: Data("one".utf8)), .directory, to: home.child(name: Data("new".utf8)))
            connection.moved(
                home.child(name: Data("one".utf8)), to: home.child(name: Data("new".utf8)), isFolder: true)
            #expect(names == ["Test Server", "new", "three"])

            app.browser.open(home.child(name: Data("new".utf8)))
            try await app.ready()
            app.controller.togglePin(nil)
            #expect(names == ["Test Server", "three"])
        }

        @Test func serversCanBeRearranged() async throws {
            let app = try await app("one/x", "two/y")
            let list = app.context.servers
            let others = ["b", "c"].map { SavedServer(host: $0) }
            try list.add(others)
            try app.select("one", "two")
            app.controller.togglePin(nil)
            let sidebar = try #require(
                app.window.all(NSOutlineView.self).first { $0.accessibilityLabel() == "Servers" })
            // Below the heading: the test server, its two folders, b, and c.
            #expect(sidebar.numberOfRows == 6)
            let source = try #require(sidebar.dataSource)
            func dragged(_ row: Int) -> (any NSPasteboardWriting)? {
                source.outlineView?(sidebar, pasteboardWriterForItem: sidebar.item(atRow: row)!)
            }
            /// `part` says how far down the row that is.
            func drop(_ row: Int, on target: Int, _ part: Double) throws {
                let drag = Drag([try #require(dragged(row))], from: sidebar)
                let area = sidebar.rect(ofRow: target)
                let place = NSPoint(x: area.midX, y: area.minY + area.height * part)
                drag.draggingLocation = sidebar.convert(place, to: nil)
                let operation = source.outlineView?(
                    sidebar, validateDrop: drag, proposedItem: nil, proposedChildIndex: 0)
                #expect(operation == .move)
                #expect(source.outlineView?(sidebar, acceptDrop: drag, item: nil, childIndex: 0) == true)
            }
            var hosts: [String] { list.servers.map(\.host) }
            #expect(dragged(0) == nil && dragged(2) == nil, "folders stay with their server")
            try drop(5, on: 4, 0.2)
            #expect(hosts == ["test", "c", "b"])
            try drop(1, on: 4, 0.8)
            #expect(hosts == ["c", "test", "b"])
            try drop(2, on: 5, 0.8)
            #expect(hosts == ["c", "b", "test"])
            try drop(2, on: 5, 0.8)
            #expect(hosts == ["c", "test", "b"], "it cannot end up between a server and its folders")
            try drop(5, on: 1, 0.2)
            #expect(hosts == ["b", "c", "test"])
            #expect(sidebar.selectedRow == 3, "what is shown stays selected")
        }

        @Test func onlySavedServersCanBeProtected() async throws {
            let app = try await app("x")
            let sheet = ServerSheetController(connectingTo: SavedServer(host: "example.com"), in: app.context.servers)
            _ = NSWindow(contentViewController: sheet)
            var results: [Bool] = []
            sheet.onDone = { server, keep in results.append(server.isGuarded && keep) }
            sheet.guards.performClick(nil)
            sheet.done.performClick(nil)
            sheet.keep.performClick(nil)
            #expect(!sheet.guards.isEnabled)
            sheet.onDone = { server, _ in results.append(server.isGuarded) }
            sheet.done.performClick(nil)
            #expect(results == [true, false])
        }

        @Test func serversCanHaveOtherIcons() async throws {
            let app = try await app("x")
            let sheet = ServerSheetController(editing: app.saved, in: app.context.servers)
            let window = NSWindow(contentViewController: sheet)
            sheet.onDone = { server, _ in try? app.context.servers.save(server) }
            #expect(sheet.icon.title == "Automatic")
            sheet.choose("Database", in: sheet.icon)
            #expect(sheet.iconColor.title == "Automatic")
            sheet.choose("Teal", in: sheet.iconColor)
            #expect(window.text.contains("Icon:"))
            sheet.done.performClick(nil)
            #expect(app.context.servers[app.saved.id]?.chosenIcon == .database)
            #expect(app.context.servers[app.saved.id]?.chosenColor == .teal)
            #expect(app.browser.connection?.server.chosenIcon == .database, "it stays connected")

            let saved = try #require(app.context.servers[app.saved.id])
            let again = ServerSheetController(editing: saved, in: app.context.servers)
            _ = again.view
            #expect(again.icon.title == "Database" && again.iconColor.title == "Teal")
            for icon in ServerIcon.allCases {
                #expect(NSImage(systemSymbolName: icon.symbol, accessibilityDescription: nil) != nil, "\(icon)")
            }
        }

        @Test func foldersOpenInPlace() async throws {
            let app = try await app("folder/inner/deep.txt", "folder/b.txt", "z.txt")
            app.files.outline.expandItem(try app.node("folder"))
            try await eventually("it opens") { app.rows.count == 4 }
            app.files.outline.expandItem(try app.node("inner"))
            try await eventually("it opens") { app.rows.count == 5 }
            #expect(app.rows == ["folder", "  inner", "    deep.txt", "  b.txt", "z.txt"])
            try await eventually("loading ends") { !app.files.isLoading }

            // A refresh finds what is new everywhere, and leaves open folders and the selection alone.
            try app.select("deep.txt")
            try app.server.add("a.txt")
            try app.server.add("folder/inner/another.txt")
            app.controller.refresh(nil)
            try await eventually("new files appear") { app.rows.count == 7 }
            #expect(app.rows == [
                "folder", "  inner", "    another.txt", "    deep.txt", "  b.txt", "a.txt", "z.txt",
            ])
            #expect(app.files.selection.map(\.item.name) == ["deep.txt"])
            try await eventually("loading ends") { !app.files.isLoading }
        }

        @Test func arranging() async throws {
            let app = try await app("file10.txt", "file9.txt", ".hidden", "zoo/x", "apple.md")
            #expect(app.rows == ["zoo", "apple.md", "file9.txt", "file10.txt"])
            app.controller.toggleFoldersOnTop(nil)
            try await eventually("folders are mixed in") { app.rows.last == "zoo" }
            app.controller.toggleHiddenFiles(nil)
            #expect(app.rows == [".hidden", "apple.md", "file9.txt", "file10.txt", "zoo"])

            app.files.outline.sortDescriptors = [NSSortDescriptor(key: "name", ascending: false)]
            try await eventually("the order is reversed") { app.rows.first == "zoo" }
            #expect(app.rows == ["zoo", "file10.txt", "file9.txt", "apple.md", ".hidden"])
        }

        @Test func searchingLooksIntoAllFoldersBelow() async throws {
            let app = try await app("Report 1.txt", "a/report 2.txt", "a/b/old report.md", "a/other.txt", ".hidden/report")
            app.files.searchText = "REPORT"
            try await eventually("everything is found") {
                app.rows == ["old report.md", "Report 1.txt", "report 2.txt"] && app.files.searchState?.isRunning == false
            }
            #expect(app.window.text.contains("3 results"))
            let found = try app.node("old report.md")
            #expect(found.path.text.hasSuffix("/a/b/old report.md"))
            #expect(found.item.location?.hasSuffix("a/b") == true)
            // Nobody could tell where they would go.
            #expect(!app.files.canAdd)

            app.files.searchText = "report.m"
            try await eventually("less is found") { app.rows == ["old report.md"] }
            app.files.searchText = "nothing like it"
            try await eventually("nothing is found") { app.window.text.contains("No Results Found") }
            app.files.searchText = "old"
            try await eventually("it is there again") { app.rows == ["old report.md"] }

            try app.select("old report.md")
            app.controller.showEnclosing(nil)
            // The results look the same, so wait until they are gone.
            try await eventually("its folder opens") { app.window.title == "b" && app.files.searchText.isEmpty }
            #expect(app.rows == ["old report.md"])
            #expect(app.files.selection.map(\.item.name) == ["old report.md"])
        }

        @Test func endingASearchShowsTheFolderAsItWas() async throws {
            let app = try await app("folder/deep.txt", "a.txt")
            app.files.outline.expandItem(try app.node("folder"))
            try await eventually("the folder opens") { app.rows == ["folder", "  deep.txt", "a.txt"] }
            app.files.searchText = "deep"
            try await eventually("it is found") { app.rows == ["deep.txt"] }
            app.files.searchText = ""
            try await eventually("everything is back") { app.rows == ["folder", "  deep.txt", "a.txt"] }
            #expect(app.files.canAdd)
        }

        @Test func searchingSaysWhatItCouldNotLookInto() async throws {
            let app = try await app("a.txt", "locked/a.txt")
            let locked = app.server.files.appending(path: "locked")
            try FileManager.default.setAttributes([.posixPermissions: 0], ofItemAtPath: locked.path)
            defer { try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: locked.path) }
            app.files.searchText = "a.txt"
            try await eventually("one is left out") {
                app.window.text.contains("1 folder couldn't be searched")
            }
            #expect(app.rows == ["a.txt"])
            #expect(app.files.searchState?.wasDenied == true)
        }

        @Test func linksLeadToFoldersAndFiles() async throws {
            let app = try await app("real/inside.txt", "file.txt")
            try FileManager.default.createSymbolicLink(
                atPath: app.server.files.appending(path: "link").path, withDestinationPath: "real")
            app.controller.refresh(nil)
            try await eventually("the link shows") { app.rows.contains("link") }
            try app.select("link")
            app.controller.openSelection(nil)
            try await eventually("the folder opens") { app.rows == ["inside.txt"] }
            #expect(app.window.title == "link")
        }

        @Test func namesThatAreNotUTF8() async throws {
            // A Mac cannot store such names, so this one stays within the app.
            let entry = Entry(
                name: Data([0x63, 0xe9]), text: "c\u{fffd}", extension: "", kind: .file, size: 1, modified: nil,
                mode: nil, permissions: nil)
            let item = FileItem(entry)
            #expect(item.name == "c\u{fffd}")
            let node = FileNode(root: RemotePath("/srv"))
            node.update([item])
            #expect(node.children?.first?.path.bytes == Data("/srv/c".utf8) + [0xe9])
        }

        @Test func aFolderThatIsGoneIsExplained() async throws {
            let app = try await app("a.txt")
            app.browser.open(app.saved, folder: RemotePath("/nowhere"))
            try await eventually("it fails") { app.window.text.contains("This Folder Does Not Exist") }
            app.controller.goBack(nil)
            try await app.ready()
            #expect(app.rows == ["a.txt"])
        }

        /// Everything the user might wait for has to leave the main thread alone.
        @Test func aHugeFolderDoesNotFreezeTheApp() async throws {
            let app = try await app()
            let connection = try #require(app.browser.connection)
            let folder = try #require(app.browser.folder)
            let items = (0..<100_000).map { number in
                FileItem(
                    entry(
                        "file \(number).\(["txt", "jpg", "html"][number % 3])", size: UInt64(number),
                        modified: Date(timeIntervalSince1970: Double(number)), mode: 0o644))
            }

            /// How long the main thread was busy at a stretch.
            func longestFreeze(_ what: String, _ action: () async throws -> Void) async throws -> Duration {
                var longest = Duration.zero
                let watch = Task {
                    while !Task.isCancelled {
                        let before = ContinuousClock.now
                        try? await Task.sleep(for: .milliseconds(1))
                        longest = max(longest, .now - before)
                    }
                }
                try await Task.sleep(for: .milliseconds(20))
                let started = ContinuousClock.now
                try await action()
                app.window.displayIfNeeded()
                let took = ContinuousClock.now - started
                try await Task.sleep(for: .milliseconds(50))
                watch.cancel()
                print("MEASURED \(what): \(took) in all, \(longest) at a stretch")
                return longest
            }

            let limit = Duration.milliseconds(400)
            #expect(try await longestFreeze("opening") {
                await app.files.show(items, in: folder, of: connection, select: nil)
            } < limit)
            #expect(app.rows(0..<2) == ["file 0.txt", "file 1.jpg"])
            app.files.outline.selectRowIndexes([50_000], byExtendingSelection: false)
            #expect(try await longestFreeze("refreshing") {
                await app.files.show(items, in: folder, of: connection, select: nil)
            } < limit)
            #expect(app.files.selection.map(\.item.name) == ["file 50000.html"])
            #expect(try await longestFreeze("sorting") {
                app.files.outline.sortDescriptors = [NSSortDescriptor(key: "name", ascending: false)]
                try await eventually("it is sorted", within: .seconds(30)) { app.rows(0..<1) == ["file 99999.txt"] }
            } < limit)
            #expect(try await longestFreeze("selecting everything") {
                app.files.outline.selectAll(nil)
            } < limit)
        }
    }
}

extension TestApp {
    func rows(_ range: Range<Int>) -> [String] {
        range.map { (files.outline.item(atRow: $0) as? FileNode)?.item.name ?? "?" }
    }
}
