import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Settings {
        private func shown(_ pane: SettingsPane) -> NSWindow {
            let window = NSWindow(contentViewController: pane)
            window.isReleasedWhenClosed = false
            return window
        }

        @Test func controlsFollowTheSettings() throws {
            Preferences.open(nil)
            defer { Preferences.open(nil) }
            let window = shown(GeneralPane(title: "General"))
            let launch = try #require(window.all(NSPopUpButton.self).first)
            let boxes = window.all(SettingButton.self)
            let inMenuBar = try #require(boxes.first { $0.title.contains("menu bar") })
            #expect(launch.indexOfSelectedItem == 0 && inMenuBar.state == .off)
            // Looking at them changes nothing.
            #expect(Preferences.settings == SettingsStore(folder: nil).current())

            // Without a window, there has to be some other way to get at the app.
            Preferences.change(.launch(value: .background))
            #expect(launch.indexOfSelectedItem == 1 && inMenuBar.state == .on)
            inMenuBar.performClick(nil)
            #expect(Preferences.settings.launch == .window && !Preferences.settings.stayInBackground)
            #expect(launch.indexOfSelectedItem == 2)
        }

        @Test func downloadsGoWhereTheUserWantsThem() async throws {
            let app = try await TestApp.start(["a.txt": "a"])
            try await app.open()
            let folder = app.server.root.appending(path: "chosen")
            Preferences.change(.downloadFolder(value: folder.path))
            #expect(FileListViewController.downloads == .downloadsDirectory, "it is not there")
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            try app.select("a.txt")
            app.files.openTargets(downloads: true)
            try await app.transfersEnd()
            #expect(try String(contentsOf: folder.appending(path: "a.txt"), encoding: .utf8) == "a")
            #expect(app.launched.isEmpty)
        }

        @Test func scriptsForTerminalsLeaveNothingBehind() throws {
            let odd = "it's $HOME \"here\""
            let script = try Terminals.script(running: ["/usr/bin/printf", "%s|", odd, "a b"], for: "example.com")
            #expect(script.lastPathComponent == "example.com.command")
            #expect(try script.resourceValues(forKeys: [.quarantinePropertiesKey]).quarantineProperties == nil)
            let (shell, output) = (Process(), Pipe())
            shell.executableURL = script
            shell.standardOutput = output
            try shell.run()
            let said = try output.fileHandleForReading.readToEnd() ?? Data()
            shell.waitUntilExit()
            #expect(String(decoding: said, as: UTF8.self) == "\(odd)|a b|")
            #expect(!FileManager.default.fileExists(atPath: script.deletingLastPathComponent().path))
        }

        @Test func onlySSHServersHaveAShell() {
            #expect(Terminals.usual != nil)
            #expect(Terminals.canOpen(SavedServer(url: URL(string: "sftp://me@example.com")!)!))
            #expect(!Terminals.canOpen(SavedServer(url: URL(string: "ftp://me@example.com")!)!))
        }

        @Test func allPanesHaveSomethingToShow() {
            for pane in [FilesPane(title: "Files"), TransfersPane(title: "Transfers")] as [SettingsPane] {
                let window = shown(pane)
                #expect(window.all(NSPopUpButton.self).allSatisfy { $0.indexOfSelectedItem >= 0 })
                #expect(pane.view.fittingSize.height > 100)
            }
        }
    }
}
