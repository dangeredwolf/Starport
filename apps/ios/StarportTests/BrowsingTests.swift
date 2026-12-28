import StarportCore
import SwiftUI
import Testing
import UIKit

@testable import Starport

extension AppTests {
    @Suite struct Browsing {
        @Test func showsWhatIsOnTheServer() async throws {
            let server = try TestServer()
            try server.add("notes.txt", "hello")
            try server.add("Photos/cat.jpg")
            try server.add(".hidden")
            let app = try await TestApp(server)
            try await app.open("")
            #expect(try app.names == ["Photos", "notes.txt"])
            #expect(try app.folder.title == "files")
            #expect(app.context.connections[app.saved.id]?.isEstablished == true)

            Preferences.showsHiddenFiles = true
            try await eventually("hidden files appear") { try app.names == ["Photos", ".hidden", "notes.txt"] }
            Preferences.foldersOnTop = false
            Preferences.sort(by: .size)
            try await eventually("the largest comes first") { try app.names.first == "notes.txt" }
        }

        @Test func foldersOpenOnTopOfEachOther() async throws {
            let server = try TestServer()
            try server.add("a/b/c.txt")
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.open(app.item("a"))
            try await app.ready()
            try app.folder.open(app.item("b"))
            try await app.ready()
            #expect(try app.names == ["c.txt"])
            #expect(app.main.trail.map(\.title) == ["files", "a", "b"])

            try app.folder.goUp()
            try await eventually("it goes back to where it came from") { app.main.trail.map(\.title) == ["files", "a"] }
            #expect(try app.names == ["b"])
        }

        @Test func pinnedFoldersAreBelowTheirServer() async throws {
            let server = try TestServer()
            try server.add("a/b/c.txt")
            let app = try await TestApp(server)
            try await app.open("")
            app.main.servers.loadViewIfNeeded()
            let list = app.main.servers.collectionView!
            #expect(list.numberOfItems(inSection: 0) == 1)
            let path = RemotePath(server.files.appending(path: "a").path)
            try app.folder.setPinned(path, true)
            try await eventually("it appears") { list.numberOfItems(inSection: 0) == 2 }

            app.main.servers.collectionView(list, didSelectItemAt: [0, 1])
            try await app.ready()
            #expect(try app.names == ["b"])
            #expect(app.main.trail.count == 1)
            #expect(app.main.servers.selected == .init(server: app.saved.id, folder: path))

            // The server still leads to where it starts, not to the folder.
            app.main.servers.collectionView(list, didSelectItemAt: [0, 0])
            try await app.ready()
            #expect(try app.folder.folder != path)

            try app.folder.setPinned(path, false)
            try await eventually("it is gone") { list.numberOfItems(inSection: 0) == 1 }
        }

        @Test func serversCanBeRearranged() async throws {
            let app = try await TestApp(try TestServer())
            let servers = app.context.servers
            try servers.add(["b", "c"].map { SavedServer(host: $0) })
            try servers.pin([RemotePath("/one"), RemotePath("/two")], on: app.saved)
            let screen = app.main.servers
            screen.loadViewIfNeeded()
            let list = screen.collectionView!
            try await eventually("they appear") { list.numberOfItems(inSection: 0) == 5 }

            var order: [String] { servers.servers.map(\.title) }
            screen.move(app.saved.id, to: [0, 1])
            #expect(order == ["Test Server", "b", "c"], "it is still above the others")
            screen.move(app.saved.id, to: [0, 3])
            #expect(order == ["b", "Test Server", "c"])
            screen.move(servers.servers[2].id, to: [0, 2])
            #expect(order == ["b", "Test Server", "c"], "it cannot end up between a server and its folders")
            screen.move(servers.servers[2].id, to: [0, 0])
            #expect(order == ["c", "b", "Test Server"])
            screen.move(servers.servers[0].id, to: nil)
            #expect(order == ["b", "Test Server", "c"])
        }

        @Test func linksToFoldersOpenAsFolders() async throws {
            let server = try TestServer()
            try server.add("real/file.txt")
            try FileManager.default.createSymbolicLink(
                atPath: server.files.appending(path: "link").path, withDestinationPath: "real")
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.open(app.item("link"))
            try await eventually("it opens") { app.main.trail.count == 2 }
            try await app.ready()
            #expect(try app.names == ["file.txt"])
        }

        @Test func searchingLooksIntoAllFoldersBelow() async throws {
            let app = try await TestApp.start([
                "Report.txt": "", "a/b/report.txt": "", "a/other.txt": "", ".hidden/report.txt": "",
            ])
            try await app.open("")
            let search = try #require(try app.folder.navigationItem.searchController)
            func look(for text: String) throws {
                search.searchBar.text = text
                try app.folder.updateSearchResults(for: search)
            }
            try look(for: "REPORT")
            try await eventually("both are found") { try app.names.map { $0.lowercased() } == ["report.txt", "report.txt"] }
            let found = try app.item("report.txt")
            #expect(try app.folder.path(of: found)?.text.hasSuffix("/a/b/report.txt") == true)
            #expect(found.location?.hasSuffix("a/b") == true)
            // Nobody could tell where they would go.
            #expect(try !app.folder.canAdd && app.folder.canChange([found]))

            try look(for: "nothing like it")
            try await eventually("nothing is found") { try app.names.isEmpty }
            try look(for: "")
            try await eventually("the folder is back") { try app.names == ["a", "Report.txt"] }
            #expect(try app.folder.canAdd)
        }

        @Test func changesByOthersShowUpAfterRefreshing() async throws {
            let server = try TestServer()
            let app = try await TestApp(server)
            try await app.open("")
            #expect(try app.names == [])
            #expect(try app.folder.contentUnavailableConfiguration != nil)
            try server.add("new.txt")
            try app.folder.refreshFolder()
            try await eventually("the new file replaces the empty state") {
                try app.names == ["new.txt"] && app.folder.contentUnavailableConfiguration == nil
            }
        }

        @Test func unknownServersAreNotTrustedWithoutAsking() async throws {
            let server = try TestServer()
            try server.add("file.txt")
            let app = try await TestApp(server, isKnown: false)
            app.main.open(app.saved, folder: RemotePath(server.files.path))
            let question = try await app.question().question
            #expect(question.title.hasPrefix("Trust the server “"))
            #expect(question.fingerprint?.value.hasPrefix("SHA256:") == true)
            try await app.answer(nil)
            try await eventually("it says so") {
                if case .failed(let error as StarportError) = try app.folder.browser.state { error.kind == .untrusted } else { false }
            }

            try app.folder.browser.reload()
            try await app.answer(0)
            try await app.ready()
            #expect(try app.names == ["file.txt"])
            let known = try String(contentsOf: app.context.folder.appending(path: "known_hosts"), encoding: .utf8)
            #expect(known.contains("127.0.0.1"))
        }

        @Test func withoutAKeyThatWorksItSaysWhatWasTried() async throws {
            let server = try TestServer(keyIsAccepted: false)
            let app = try await TestApp(server)
            app.main.open(app.saved)
            try await eventually("it gives up") {
                if case .failed(let error as StarportError) = try app.folder.browser.state {
                    error.kind == .authenticationFailed && error.message.contains("Test Key")
                } else { false }
            }
        }

        @Test func disconnectingLeavesNothingOnTheScreen() async throws {
            let server = try TestServer()
            let app = try await TestApp(server)
            try await app.open("")
            app.context.connections.all.forEach(app.context.connections.close)
            #expect(app.main.trail.isEmpty)
            #expect(app.main.activity == nil)
        }

        @Test func windowsComeBackToWhereTheyWere() async throws {
            let server = try TestServer()
            try server.add("a/b/c.txt")
            let app = try await TestApp(server)
            try await app.open("")
            try app.folder.open(app.item("a"))
            try await app.ready()
            let activity = try #require(app.main.activity)

            let other = MainViewController(app: app.context)
            other.restore(activity)
            #expect(other.trail.count == 2)
            #expect(other.server == app.saved)
        }

        @Test func linksLeadToFoldersOnKnownServers() async throws {
            let server = try TestServer()
            try server.add("a/c.txt")
            let app = try await TestApp(server)
            let folder = server.files.appending(path: "a").path
            app.main.open(URL(string: "sftp://127.0.0.1:\(server.port)\(folder)")!)
            try await app.ready()
            #expect(try app.names == ["c.txt"])
            #expect(app.main.server == app.saved)
        }

        @Test func linksToUnknownServersAskFirst() async throws {
            let app = try await TestApp(try TestServer())
            app.main.open(URL(string: "ftp://127.0.0.1:1/www")!)
            _ = try await app.presented(UIHostingController<ServerForm>.self)
            #expect(app.main.server == nil)
            #expect(app.context.connections.all.isEmpty)
        }

        @Test func openingEditedServerDoesNotClearDisplayOnOldDisconnect() async throws {
            let server = try TestServer()
            try server.add("root.txt", "root")
            try server.add("sub/inside.txt", "inside")
            let app = try await TestApp(server)
            try await app.open("")
            #expect(try app.names == ["sub", "root.txt"])

            var edited = app.saved
            edited.folder = server.files.appending(path: "sub").path
            try app.context.servers.save(edited)
            app.main.open(edited)
            try await app.ready()
            #expect(!app.main.trail.isEmpty)
            #expect(try app.names == ["inside.txt"])
        }

        @Test func delayedWaitingDoesNotCoverUnansweredQuestion() async throws {
            let server = try TestServer()
            let app = try await TestApp(server)
            let question = Question(
                symbol: "questionmark.circle", title: "Conflict?", choices: [.init(title: "Replace")])
            let work = Task {
                try await app.main.waiting("Uploading") {
                    try await Task.sleep(for: .milliseconds(50))
                    return await app.main.ask(question)?.choice
                }
            }
            let presented = try await app.question()
            #expect(presented.question.title == "Conflict?")
            // Wait well past Waiting's 400ms delay; the question must remain topmost and reachable.
            try await Task.sleep(for: .milliseconds(500))
            #expect(app.main.topmost === presented)
            try await app.answer(0)
            #expect(try await work.value == 0)
        }

        @Test func consecutiveAnimatedQuestionsCompleteWithoutHanging() async throws {
            let server = try TestServer()
            let app = try await TestApp(server)
            UIView.setAnimationsEnabled(true)
            defer { UIView.setAnimationsEnabled(false) }

            let q1 = Question(symbol: "1.circle", title: "First", choices: [.init(title: "OK")])
            let q2 = Question(symbol: "2.circle", title: "Second", choices: [.init(title: "OK")])
            let task = Task { () -> (Int?, Int?) in
                let a1 = await app.main.ask(q1)?.choice
                let a2 = await app.main.ask(q2)?.choice
                return (a1, a2)
            }
            let first = try await app.question()
            #expect(first.question.title == "First")
            try await app.answer(0)
            let second = try await app.question()
            #expect(second.question.title == "Second")
            try await app.answer(0)
            let answers = await task.value
            #expect(answers.0 == 0 && answers.1 == 0)
        }
    }
}
