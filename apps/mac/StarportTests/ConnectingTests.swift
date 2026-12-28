import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Connecting {
        @available(macOS 15, *)
        @Test func localAccessGrantedWhileConnecting() async throws {
            let server = try await TestServer()
            let app = try TestApp(server)
            try server.add("file")
            try server.stop()
            app.browser.open(app.saved)
            let access = try #require(app.browser.localAccess)
            access.updates.yield(.blocked)
            // Stay in Connecting past the short wait for an ordinary path change.
            try await Task.sleep(for: .milliseconds(600))
            guard case .loading = app.browser.state else {
                Issue.record("Showed an error while waiting for local network access")
                return
            }
            try await server.start()
            access.updates.yield(.ready)
            try await app.ready()
            #expect(app.rows == ["file"])
        }

        @available(macOS 15, *)
        @Test(arguments: [false, true])
        func localAccessCannotHideAPersistentFailure(earlyChange: Bool) async throws {
            let server = try await TestServer()
            let app = try TestApp(server)
            try server.stop()
            var attempts = 0
            let update = app.browser.onChange
            app.browser.onChange = { [weak browser = app.browser] in
                if case .loading = browser?.state { attempts += 1 }
                update()
            }
            app.browser.open(app.saved, folder: .root)
            if earlyChange { app.context.networkChanged() }
            try await eventually("the connection fails") { !app.browser.isLoading }
            guard case .failed(let error as StarportError) = app.browser.state else {
                Issue.record("Expected a connection error")
                return
            }
            #expect(error.kind == .unreachable)
            #expect(attempts == (earlyChange ? 2 : 1))
        }

        @Test func ftpEncryptionIsAConnectionOption() async throws {
            let app = try TestApp(try await TestServer())
            app.controller.connectToServer(nil)
            let window = try await app.sheet()
            let sheet = try #require(window.contentViewController as? ServerSheetController)
            var saved: SavedServer?
            sheet.onDone = { server, _ in saved = server }

            #expect(sheet.protocolMenu.itemTitles == ["SFTP (SSH)", "FTP", "S3/compatible", "SMB (Windows)", "WebDAV", "NFS"])
            #expect(!window.text.contains("Encryption:"))
            sheet.choose("FTP", in: sheet.protocolMenu)
            #expect(window.text.contains("Encryption:"))
            #expect(sheet.encryption.title == "Explicit TLS")
            #expect(sheet.port.placeholderString == "21")
            #expect(window.text.contains("Recommended for most FTP servers"))
            sheet.choose("Implicit TLS (legacy)", in: sheet.encryption)
            #expect(sheet.port.placeholderString == "990")
            #expect(window.text.contains("Only for older servers"))
            sheet.choose("None (insecure)", in: sheet.encryption)
            #expect(sheet.port.placeholderString == "21")
            let warning = try #require(window.all(NSTextField.self).first {
                $0.stringValue.contains("can read your password and files")
            })
            #expect(!warning.isHiddenOrHasHiddenAncestor)
            #expect(warning.frame.height >= warning.fittingSize.height)
            sheet.choose("SFTP (SSH)", in: sheet.protocolMenu)
            #expect(!window.text.contains("Encryption:"))
            #expect(sheet.port.placeholderString == "22")
            sheet.choose("NFS", in: sheet.protocolMenu)
            #expect(!window.text.contains("Encryption:"), "there is none")
            #expect(window.text.contains("does not support encryption"))
            #expect(window.text.contains("User ID:"))
            #expect(sheet.port.placeholderString == "2049")

            sheet.type("ftps://alice@example.com:2121", into: sheet.host)
            #expect(sheet.protocolMenu.title == "FTP")
            #expect(sheet.encryption.title == "Implicit TLS (legacy)")
            sheet.choose("Explicit TLS", in: sheet.encryption)
            try await app.press("Connect")
            #expect(saved?.kind == .ftpTLS)
            #expect(saved?.port == 2121)
        }

        @Test(arguments: [
            (SavedServer.Kind.ftpTLS, "Explicit TLS"), (.ftpImplicitTLS, "Implicit TLS (legacy)"),
            (.ftpUnencrypted, "None (insecure)"),
        ])
        func editingFTPShowsSavedEncryption(kind: SavedServer.Kind, title: String) {
            let sheet = ServerSheetController(editing: SavedServer(kind: kind, host: "example.com"), in: ServerList(folder: noFolder))
            _ = sheet.view
            #expect(sheet.protocolMenu.title == "FTP")
            #expect(sheet.encryption.title == title)
        }

        @Test func keysAreEnough() async throws {
            let server = try await TestServer()
            try server.add("hello.txt")
            let app = try TestApp(server)
            try await app.open()
            #expect(app.rows == ["hello.txt"])
            #expect(app.window.title == "files")
            #expect(app.window.subtitle == "Test Server")
            #expect(app.window.attachedSheet == nil)
        }

        /// Somebody on the SSH server in tests/servers, as nobody can use sudo here without a password.
        private func alice() async throws -> TestApp {
            let server = try await TestServer()
            let config = """
                Host 127.0.0.1
                IdentityAgent none
                UserKnownHostsFile \(server.path("known_hosts"))
                GlobalKnownHostsFile none

                """
            try config.write(toFile: server.path("ssh_config"), atomically: true, encoding: .utf8)
            let app = try TestApp(server)
            let login = SecretPurpose.password(user: "alice", host: "127.0.0.1", port: 2125, scheme: .sftp)
            await app.secrets.store("wonderland", for: login)
            app.saved = SavedServer(name: "Real Server", host: "127.0.0.1", port: 2125, user: "alice")
            try app.context.servers.save(app.saved)
            app.browser.open(app.saved, folder: RemotePath("/srv"))
            try await app.press("Trust and Connect")
            try await app.ready()
            return app
        }

        private func shield(_ controller: BrowserWindowController) -> String? {
            controller.window?.toolbar?.items.first { $0.itemIdentifier.rawValue == "sudo" }?.label
        }

        /// Agrees to what was asked because of something that was refused.
        private func enterSudo(_ app: TestApp, for what: String) async throws {
            try await eventually("sudo is offered") {
                app.window.attachedSheet?.text.contains("Enter Sudo Mode?") == true
            }
            #expect(try await app.sheet().text.contains("\(what) requires elevated permissions"))
            try await app.press("Enter Sudo Mode")
        }

        /// Deletes something in sudo mode, for which there is nothing else to ask.
        private func delete(_ name: String, in app: TestApp) async throws {
            try await app.delete(name)
            #expect(app.window.attachedSheet == nil)
        }

        @Test(.enabled(if: TestServer.accepts(2125), "needs tests/servers"))
        func whatIsRefusedEntersSudoModeAndStaysInIt() async throws {
            let app = try await alice()
            let ordinary = try #require(app.browser.connection)
            app.controller.newFolder(nil)
            try await eventually("sudo is offered") { app.window.attachedSheet != nil }
            try await app.press("Cancel")
            #expect(app.browser.connection === ordinary)
            // There is nothing to get out of yet.
            #expect(shield(app.controller) == nil)

            app.controller.newFolder(nil)
            try await enterSudo(app, for: "Creating “/srv/untitled folder”")
            try await eventually("its name can be edited") { app.window.firstResponder is NSTextView }
            #expect(app.rows.contains("untitled folder"))
            let elevated = try #require(app.browser.connection)
            #expect(elevated.ordinary === ordinary && !elevated.isClosed && app.files.connection === elevated)
            #expect(shield(app.controller) == "Exit Sudo Mode…")
            #expect(app.window.title.hasPrefix("Sudo"))

            // From now on, nobody asks.
            let editor = try #require(app.window.firstResponder as? NSTextView)
            editor.string = "renamed"
            app.window.makeFirstResponder(nil)
            try await eventually("it has its name") { app.rows.contains("renamed") }
            #expect(app.window.attachedSheet == nil)
            app.browser.open(RemotePath("/srv/renamed"))
            try await app.ready()
            app.browser.goUp()
            try await app.ready()
            try await delete("renamed", in: app)
            #expect(app.browser.connection === elevated)

            // Other tabs are not in sudo mode.
            let other = BrowserWindowController(app: app.context)
            other.window?.orderBack(nil)
            defer { other.close() }
            other.browser.open(app.saved, folder: RemotePath("/srv"))
            try await eventually("it is shown") { if case .ready = other.browser.state { true } else { false } }
            #expect(shield(other) == nil && shield(app.controller) == "Exit Sudo Mode…")

            // The shield leads out of it, and nowhere else.
            app.controller.toggleSudo(nil)
            try await app.press("Stay in Sudo Mode")
            #expect(app.browser.connection === elevated)
            app.controller.toggleSudo(nil)
            #expect(try await app.sheet().text.contains("Exit Sudo Mode?"))
            try await app.press("Exit Sudo Mode")
            try await eventually("the shield is gone") { shield(app.controller) == nil }
            #expect(app.browser.connection === ordinary && elevated.isClosed)
            #expect(!app.window.title.hasPrefix("Sudo"))
        }

        @Test(.enabled(if: TestServer.accepts(2125), "needs tests/servers"))
        func refusedUploadsAndEditsEnterSudoMode() async throws {
            let app = try await alice()
            try app.server.add("upload.txt", "one")
            app.files.upload([app.server.files.appending(path: "upload.txt")])
            try await app.transfersEnd()
            try await enterSudo(app, for: "Uploading “upload.txt” to “srv”")
            try await eventually("it arrives") { app.rows.contains("upload.txt") }
            try await app.transfersEnd()
            #expect(app.context.transfers.transfers.count == 1)
            #expect(shield(app.controller) == "Exit Sudo Mode…")
            app.browser.exitSudo()
            try await app.ready()

            // Everybody may read it, but not change it.
            try app.select("upload.txt")
            app.controller.openSelection(nil)
            try await eventually("it is opened") { !app.launched.isEmpty }
            try "one two".write(to: app.launched[0].file, atomically: true, encoding: .utf8)
            try await eventually("it is refused") {
                app.window.attachedSheet?.text.contains("couldn't be saved") == true
            }
            try await app.press("Enter Sudo Mode")
            try await enterSudo(app, for: "Saving “/srv/upload.txt”")
            try await eventually("it is saved") { app.context.edits.unsent.isEmpty }
            #expect(app.browser.connection?.ordinary != nil)
            // Again, without any more questions.
            try "one two three".write(to: app.launched[0].file, atomically: true, encoding: .utf8)
            try await eventually("the new size is shown") { try app.node("upload.txt").item.size == 13 }
            #expect(app.window.attachedSheet == nil)
            try await delete("upload.txt", in: app)
        }

        @Test(.enabled(if: TestServer.accepts(2125), "needs tests/servers"))
        func sudoModeEndsWhenItIsNotUsed() async throws {
            let limit = Browser.sudoLimit
            defer { Browser.sudoLimit = limit }
            Browser.sudoLimit = 2
            let app = try await alice()
            let ordinary = try #require(app.browser.connection)
            app.controller.newFolder(nil)
            try await enterSudo(app, for: "Creating “/srv/untitled folder”")
            try await eventually("it is elevated") { app.browser.connection?.ordinary != nil }
            let elevated = try #require(app.browser.connection)
            try await eventually("its name can be edited") { app.window.firstResponder is NSTextView }
            app.window.makeFirstResponder(nil)
            // Not while it is used.
            for _ in 0..<8 {
                try await Task.sleep(for: .milliseconds(500))
                app.browser.refresh()
            }
            #expect(app.browser.connection === elevated)
            try await delete("untitled folder", in: app)
            try await eventually("it ends") { app.browser.connection === ordinary }
            #expect(elevated.isClosed && shield(app.controller) == nil)
            try await app.ready()
        }

        @Test func sudoAlwaysAsksEvenWithASavedPassword() async throws {
            let server = try await TestServer()
            let app = try TestApp(server)
            try await app.open()
            let ordinary = try #require(app.browser.connection)
            let purpose = SecretPurpose.sudo(user: NSUserName(), host: "127.0.0.1", port: server.port)
            await app.secrets.store("saved", for: purpose)

            let passwordless = try await ordinary.prepareSudo().isPasswordless()

            // Nobody needs sudo before something was refused.
            let menu = NSMenu()
            let item = menu.addItem(
                withTitle: "", action: #selector(BrowserWindowController.toggleSudo), keyEquivalent: "")
            item.target = app.controller
            menu.update()
            #expect(item.isHidden)
            let locked = server.files.appending(path: "locked")
            try FileManager.default.createDirectory(at: locked, withIntermediateDirectories: true)
            try FileManager.default.setAttributes([.posixPermissions: 0], ofItemAtPath: locked.path)
            defer { try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: locked.path) }
            app.browser.open(RemotePath(locked.path))
            try await eventually("it is refused") {
                if case .failed = app.browser.state { true } else { false }
            }
            menu.update()
            #expect(!item.isHidden && item.title == "Enter Sudo Mode…")
            // That is only for getting out of it.
            #expect(shield(app.controller) == nil)

            for _ in 0..<2 {
                app.controller.toggleSudo(nil)
                let sheet = try await app.sheet()
                #expect(sheet.text.contains("Enter Sudo Mode"))
                if passwordless {
                    #expect(sheet.text.contains("has passwordless sudo enabled"))
                    #expect(sheet.all(NSSecureTextField.self).isEmpty)
                } else {
                    #expect(sheet.all(NSSecureTextField.self).first?.stringValue == "saved")
                    #expect(sheet.all(NSTextField.self).contains { $0.stringValue == NSUserName() && !$0.isEnabled })
                }
                try await app.press("Cancel")
                // Nobody is that fast.
                try await Task.sleep(for: .milliseconds(100))
                #expect(app.browser.connection === ordinary)
                #expect(app.browser.connection?.ordinary == nil)
                #expect(app.context.connections.all.count == 1)
            }
        }

        @Test func linksToUnknownServersAskFirst() async throws {
            let app = try TestApp(try await TestServer())
            let link = try #require(URL(string: "ftp://ann@127.0.0.1:1/www"))
            app.controller.openLink(to: try #require(app.context.servers.server(for: link)))
            let window = try await app.sheet()
            let sheet = try #require(window.contentViewController as? ServerSheetController)
            #expect(!sheet.isEditing && sheet.done.title == "Connect")
            #expect(sheet.host.stringValue == "127.0.0.1" && sheet.port.stringValue == "1")
            #expect(sheet.user.stringValue == "ann" && sheet.folder.stringValue == "/www")
            #expect(app.browser.location == nil && app.context.connections.all.isEmpty)

            try await app.press("Cancel")
            #expect(app.browser.location == nil && app.context.connections.all.isEmpty)
            #expect(app.context.servers.servers == [app.saved])

            app.controller.openLink(to: try #require(app.context.servers.server(for: link)))
            try await app.press("Connect")
            #expect(app.browser.location?.server.host == "127.0.0.1")
        }

        @Test func linksToSavedServersConnect() async throws {
            let server = try await TestServer()
            try server.add("hello.txt")
            let app = try TestApp(server)
            let link = try #require(URL(string: "sftp://test\(server.files.path)"))
            app.controller.openLink(to: try #require(app.context.servers.server(for: link)))
            try await app.ready()
            #expect(app.rows == ["hello.txt"])
            #expect(app.window.attachedSheet == nil)
        }

        @Test func aKeyCanBeChosenForAServer() async throws {
            let server = try await TestServer()
            try server.add("hello.txt")
            let app = try TestApp(server)
            let sheet = ServerSheetController(editing: app.saved, in: app.context.servers)
            let window = NSWindow(contentViewController: sheet)
            var saved = app.saved
            sheet.onDone = { server, _ in saved = server }

            // Only this one counts, although the one in the configuration would work.
            sheet.use(key: server.root.appending(path: "host"))
            #expect(window.text.contains("will use this SSH key"))
            sheet.done.performClick(nil)
            #expect(saved.sshKey == server.root.appending(path: "host").path)
            app.browser.open(saved)
            try await eventually("it fails") { app.window.text.contains("Couldn't Log In") }
            #expect(app.window.text.contains("host: refused by the server"))
            #expect(!app.window.text.contains("key: refused by the server"))

            saved.sshKey = server.root.appending(path: "key").path
            app.browser.open(saved)
            try await app.ready()
            #expect(app.rows == ["hello.txt"])
        }

        private var noFolder: URL { .temporaryDirectory.appending(path: UUID().uuidString) }

        @Test func bookmarksCanBeImported() async throws {
            let app = try TestApp(try await TestServer())
            defer { app.controller.close() }
            let file = app.server.root.appending(path: "WinSCP.ini")
            try """
                [Sessions\\Bakery]
                HostName=bakery.example.com
                UserName=me
                [Sessions\\Florist]
                HostName=florist.example.com
                """.write(to: file, atomically: true, encoding: .utf8)
            let sheet = ImportSheetController(servers: app.context.servers, files: [file])
            app.window.contentViewController?.presentAsSheet(sheet)
            try await eventually("they are listed") { sheet.rows.count == 2 }
            #expect(sheet.all.state == .on)
            let boxes = sheet.table.view(atColumn: 0, row: 1, makeIfNecessary: true)?.subviews.compactMap { $0 as? NSButton }
            try #require(boxes?.first).performClick(nil)
            #expect(sheet.all.state == .mixed)
            try await app.press("Import")
            let added = app.context.servers.servers.filter { $0.host.hasSuffix(".example.com") }
            #expect(added.map(\.title) == ["Bakery"])
            #expect(added.first?.user == "me")
        }

        @Test func explainsHowToAllowAccessToBookmarks() async throws {
            let app = try TestApp(try await TestServer())
            defer { app.controller.close() }
            let file = app.server.root.appending(path: "WinSCP.ini")
            try "[Sessions\\Bakery]\nHostName=bakery.example.com".write(to: file, atomically: true, encoding: .utf8)
            let folder = app.server.root.appending(path: "Bookmarks")
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            let sheet = ImportSheetController(servers: app.context.servers, files: [file])
            app.window.contentViewController?.presentAsSheet(sheet)
            try await eventually("it is listed") { sheet.rows.count == 1 }
            let isShown = { (title: String) in try !app.sheetButton(title).isHidden }
            #expect(try !isShown("Open Folder…"))

            let cyberduck = BlockedFolder(app: "Cyberduck", folder: folder.path)
            let transmit = BlockedFolder(app: "Transmit", folder: "/nowhere")
            let found = sheet.rows.map(\.bookmark)
            sheet.show(Bookmarks(found: found, note: "", blocked: [cyberduck, transmit]))
            let text = { app.window.attachedSheet?.text ?? "" }
            #expect(text().contains("Bookmarks of Cyberduck"))
            #expect(try isShown("Open Folder…") && !isShown("Import"))

            sheet.load([folder], granted: cyberduck)
            try await eventually("it says that it is empty") { text().contains("no bookmarks of Cyberduck") }
            #expect(try isShown("Open Folder…"))

            try """
                <plist><dict><key>Protocol</key><string>sftp</string>
                <key>Hostname</key><string>florist.example.com</string></dict></plist>
                """.write(to: folder.appending(path: "1.duck"), atomically: true, encoding: .utf8)
            sheet.load([folder], granted: cyberduck)
            try await eventually("the next one is explained") { text().contains("Bookmarks of Transmit") }
            try app.sheetButton("Skip").performClick(nil)
            #expect(try isShown("Import") && !isShown("Open Folder…") && !isShown("Skip"))
            #expect(sheet.rows.map(\.bookmark.title) == ["Bakery", "florist.example.com"])
            try await app.press("Import")
        }

        @Test func tunnelsAreInTheSidebar() async throws {
            let app = try TestApp(try await TestServer())
            defer { app.controller.close() }
            app.controller.newTunnel(nil)
            let window = try await app.sheet()
            let sheet = try #require(window.contentViewController as? TunnelSheetController)
            #expect(sheet.server.menu.itemTitles.contains("Test Server"))
            let port = try #require(sheet.ports.first)
            #expect(port.remove.isHidden)
            sheet.name.stringValue = "Database"
            port.destination.stringValue = "127.0.0.1:1"
            try await app.press("Connect")
            try await eventually("it is connected") { app.context.tunnels.reports.first?.phase == .connected }
            let report = try #require(app.context.tunnels.reports.first)
            try await eventually("it is shown") { app.window.text.contains("Database") }
            let listener = try #require(UInt16(report.localAddress?.split(separator: ":").last ?? ""))
            #expect(TestServer.accepts(listener))
            await app.context.tunnels.stopAll()?.value
            #expect(!TestServer.accepts(listener))
            try app.context.tunnels.remove(report.tunnel.id)
        }

        @Test func chosenKeysAreOnlyForSFTP() throws {
            let sheet = ServerSheetController(editing: SavedServer(host: "example.com", sshKey: "~/.ssh/work"), in: ServerList(folder: noFolder))
            _ = sheet.view
            var saved: SavedServer?
            sheet.onDone = { server, _ in saved = server }
            #expect(sheet.sshKey.stringValue == "~/.ssh/work")
            sheet.use(key: .homeDirectory.appending(path: ".ssh/other"))
            #expect(sheet.sshKey.stringValue == "~/.ssh/other")
            sheet.choose("FTP", in: sheet.protocolMenu)
            sheet.done.performClick(nil)
            #expect(try #require(saved).sshKey == nil)
        }

        @Test func unknownServersAreAskedAboutOnce() async throws {
            let server = try await TestServer(isKnown: false)
            try server.add("hello.txt")
            let app = try TestApp(server)
            app.browser.open(app.saved)
            let sheet = try await app.sheet()
            #expect(sheet.text.contains("Trust the server “"))
            #expect(sheet.text.contains("SHA256:"))
            try await app.press("Trust and Connect")
            try await app.ready()

            // The answer is in known_hosts, for ssh to use as well.
            let again = try TestApp(server)
            try await again.open()
            #expect(again.rows == ["hello.txt"])
        }

        @Test func decliningAQuestionLeavesTheWindowUsable() async throws {
            let server = try await TestServer(isKnown: false)
            let app = try TestApp(server)
            app.browser.open(app.saved)
            try await app.press("Cancel")
            try await eventually("it says so") { app.window.text.contains("Was Not Accepted") }
            app.window.all(NSButton.self).first { $0.title == "Try Again" }?.performClick(nil)
            try await app.press("Trust and Connect")
            try await app.ready()
        }

        @Test func movingOnTakesTheQuestionAway() async throws {
            let server = try await TestServer(isKnown: false)
            let app = try TestApp(server)
            app.browser.open(app.saved)
            _ = try await app.sheet()
            app.browser.stop()
            try await eventually("the sheet goes away") { app.window.attachedSheet == nil }
        }

        @Test func refusedKeysAreExplained() async throws {
            let server = try await TestServer(keyIsAccepted: false)
            let app = try TestApp(server)
            app.browser.open(app.saved)
            try await eventually("it fails") { app.window.text.contains("Couldn't Log In") }
            #expect(app.window.text.contains("key: refused by the server"))
            #expect(app.window.attachedSheet == nil)
        }

        @Test func aDeadServerCanBeLeftAtAnyTime() async throws {
            let server = try await TestServer()
            try server.add("hello.txt")
            let app = try TestApp(server)
            // Reserved for documentation, so nothing answers and nothing says so either.
            app.browser.open(SavedServer(name: "Dead", host: "192.0.2.1"))
            try await Task.sleep(for: .milliseconds(500))
            #expect(app.window.text.contains("Connecting to “Dead”…"))
            try await app.open()
            #expect(app.rows == ["hello.txt"])
            app.browser.goBack()
            app.window.all(NSButton.self).first { $0.title == "Cancel" }?.performClick(nil)
            #expect(app.window.text.contains("Stopped"))
        }

        @Test func recoversWhenTheServerDropsTheConnection() async throws {
            let server = try await TestServer()
            try server.add("folder/hello.txt")
            let app = try TestApp(server)
            try await app.open()
            // Another connection may be on its way, for the transfers to come.
            let before = server.logins
            #expect(before > 0)
            try server.dropConnections()
            try await app.open("folder")
            #expect(app.rows == ["hello.txt"])
            #expect(server.logins > before)
        }

        @Test func disconnectingEmptiesTheWindow() async throws {
            let server = try await TestServer()
            try server.add("one/two/x")
            let app = try TestApp(server)
            try await app.open()
            try await app.open("one")
            try await app.open("one/two")
            app.controller.goBack(nil)
            try await app.ready()
            let bar = try #require(app.window.all(PathBar.self).first)
            #expect(!bar.isHidden)
            #expect(app.browser.canGoBack && app.browser.canGoForward)

            app.controller.disconnect(nil)
            #expect(app.window.text.contains("No Server Selected"))
            #expect(bar.isHidden)
            #expect(app.browser.location == nil)
            #expect(!app.browser.canGoBack && !app.browser.canGoForward && !app.browser.canGoUp)
            app.controller.goBack(nil)
            app.controller.goForward(nil)
            app.controller.goHome(nil)
            app.controller.refresh(nil)
            #expect(app.context.connections.all.isEmpty)

            try await app.open()
            #expect(!bar.isHidden)
            #expect(!app.browser.canGoBack && !app.browser.canGoForward)
        }

        @Test func passwordsAreAskedForAndSaved() async throws {
            let secrets = MemorySecrets()
            let folder = URL(filePath: NSTemporaryDirectory()).appending(path: UUID().uuidString)
            let server = SavedServer(kind: .ftpTLS, host: "example.com", user: "alice")
            let questions = Questions(
                server: server, secrets: secrets, certificates: TrustedCertificates(folder: folder),
                dialogs: SheetDialogs())
            let context = AppContext(folder: folder, secrets: secrets)
            let controller = BrowserWindowController(app: context)
            defer { controller.close() }
            let window = try #require(controller.window)
            window.orderBack(nil)
            let purpose = SecretPurpose.password(user: "alice", host: "example.com", port: 21, scheme: .ftpTls)

            func answer(_ password: String, retry: Bool) async throws -> SecretAnswer? {
                async let result = questions.secret(
                    request: .password(user: "alice", host: "example.com", port: 21, attempts: [], retry: retry),
                    jumpHost: nil)
                try await eventually("it asks") { window.attachedSheet != nil }
                let sheet = try #require(window.attachedSheet)
                #expect(sheet.text.contains(retry ? "not accepted" : "Password for alice"))
                sheet.all(NSSecureTextField.self).first?.stringValue = password
                sheet.all(NSButton.self).first { $0.title == "Connect" }?.performClick(nil)
                return await result
            }
            #expect(try await answer("wrong", retry: false) == SecretAnswer(secret: "wrong", remember: true))
            #expect(try await answer("right", retry: true)?.secret == "right")
            // When to save it is up to the core.
            #expect(await secrets.secrets.isEmpty)
            await questions.saveSecret(purpose: purpose, secret: "right")
            #expect(await questions.savedSecret(purpose: purpose) == "right")
        }
    }
}
