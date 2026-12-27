import AppKit
import StarportCore
import UniformTypeIdentifiers

/// Opens shells on servers, in whichever app the user has for that.
enum Terminals {
    static func canOpen(_ server: SavedServer) -> Bool { server.kind == .sftp }

    #if MAC_APP_STORE
    static let actionTitle: LocalizedStringResource = "Copy SSH Command"

    /// A sandboxed app cannot reliably launch a terminal with arbitrary arguments or create
    /// an executable .command file. The user's terminal reads its own SSH configuration.
    static func open(_ server: SavedServer, in context: AppContext) async throws {
        guard let command = try server.serverAddress.shellCommand(
            known: context.servers.known, ssh: .system(configFile: nil))
        else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(command.map(quoted).joined(separator: " "), forType: .string)
    }
    #else
    static let actionTitle: LocalizedStringResource = "Open SSH Session"

    private struct Known {
        let app: URL
        let arguments: [String]?
    }

    private static var known: [Known] {
        terminals().compactMap { terminal in
            terminal.ids.compactMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:)).first
                .map { Known(app: $0, arguments: terminal.arguments) }
        }
    }

    static var installed: [URL] { known.map(\.app) }

    /// What the user has told the system to run scripts in, or else the one that comes with it. Editors say
    /// that they open scripts as well.
    static var usual: URL? {
        let script = UTType("com.apple.terminal.shell-script")
        let preferred = script.flatMap(NSWorkspace.shared.urlForApplication(toOpen:))
        if let preferred, installed.contains(preferred) { return preferred }
        return NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Terminal")
    }

    static var chosen: URL? {
        Preferences.settings.terminal.flatMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:)) ?? usual
    }

    static func open(_ server: SavedServer, in context: AppContext) async throws {
        let command = try server.serverAddress.shellCommand(known: context.servers.known, ssh: context.ssh)
        guard let command, let app = chosen else { return }
        let configuration = NSWorkspace.OpenConfiguration()
        if let arguments = known.first(where: { $0.app == app })?.arguments {
            configuration.arguments = arguments + command
            // One that is running already would not get to see them.
            configuration.createsNewApplicationInstance = true
            try await NSWorkspace.shared.openApplication(at: app, configuration: configuration)
            return
        }
        let script = try script(running: command, for: server.host)
        do {
            try await NSWorkspace.shared.open([script], withApplicationAt: app, configuration: configuration)
        } catch {
            try? FileManager.default.removeItem(at: script.deletingLastPathComponent())
            throw error
        }
    }

    /// Terminals show its name. It is in a folder of its own, and removes that before anything else.
    static func script(running command: [String], for host: String) throws -> URL {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appending(path: "Starport Shell \(UUID().uuidString)")
        try files.createDirectory(at: folder, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        do {
            var script = folder.appending(path: "\(host).command")
            let lines = [
                "#!/bin/sh", "rm -rf \(quoted(folder.path))", "exec \(command.map(quoted).joined(separator: " "))", "",
            ]
            try Data(lines.joined(separator: "\n").utf8).write(to: script)
            try files.setAttributes([.posixPermissions: 0o700], ofItemAtPath: script.path)
            // Everything that Starport saves is marked as coming from elsewhere, which is not true for this.
            var values = URLResourceValues()
            values.quarantineProperties = nil
            try script.setResourceValues(values)
            return script
        } catch {
            try? files.removeItem(at: folder)
            throw error
        }
    }

    #endif

    private static func quoted(_ text: String) -> String {
        "'\(text.replacing("'", with: #"'\''"#))'"
    }
}
