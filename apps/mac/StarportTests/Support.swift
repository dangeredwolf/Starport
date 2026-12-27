import AppKit
import StarportCore
import Testing

@testable import Starport

/// All tests belong in here. They share one screen, so they run one after another.
@Suite(.serialized)
enum AppTests {}

/// A real OpenSSH server running as the current user, serving the folder `files`.
final class TestServer {
    let root: URL
    let files: URL
    let port: UInt16
    private var process = Process()

    init(isKnown: Bool = true, keyIsAccepted: Bool = true) async throws {
        root = URL(filePath: "/tmp/starport-app-\(UUID().uuidString.prefix(8))").resolvingSymlinksInPath()
        files = root.appending(path: "files")
        port = UInt16.random(in: 20_000...60_000)
        try FileManager.default.createDirectory(at: files, withIntermediateDirectories: true)
        for key in ["host", "key"] {
            try Self.run("/usr/bin/ssh-keygen", ["-q", "-t", "ed25519", "-N", "", "-f", path(key)])
        }
        let key = keyIsAccepted ? try String(contentsOfFile: path("key.pub"), encoding: .utf8) : ""
        try write(key, to: "authorized_keys")
        try write(
            """
            ListenAddress 127.0.0.1
            Port \(port)
            HostKey \(path("host"))
            PidFile none
            AuthorizedKeysFile \(path("authorized_keys"))
            StrictModes no
            UsePAM no
            PerSourcePenalties no
            PasswordAuthentication no
            KbdInteractiveAuthentication no
            Subsystem sftp internal-sftp -d \(files.path)
            """, to: "sshd_config")
        // Isolated from this Mac's own configuration, keys and known hosts.
        try write(
            """
            Host test
            HostName 127.0.0.1
            Port \(port)
            IdentityAgent none
            IdentityFile \(path("key"))
            UserKnownHostsFile \(path("known_hosts"))
            GlobalKnownHostsFile none

            """, to: "ssh_config")
        if isKnown {
            let host = try String(contentsOfFile: path("host.pub"), encoding: .utf8)
            try write("[127.0.0.1]:\(port) \(host)", to: "known_hosts")
        }
        try await start()
    }

    func start() async throws {
        process = Process()
        process.executableURL = URL(filePath: "/usr/sbin/sshd")
        process.arguments = ["-D", "-f", path("sshd_config"), "-E", path("log")]
        try process.run()
        let port = port
        try await eventually("the server starts") { Self.accepts(port) }
    }

    /// As if it had been switched off.
    func stop() throws {
        // Without the server they would no longer be known as its children.
        process.suspend()
        try dropConnections()
        process.resume()
        process.terminate()
        process.waitUntilExit()
    }

    deinit {
        process.terminate()
        try? FileManager.default.removeItem(at: root)
    }

    /// Existing connections die, but new ones are welcome.
    func dropConnections() throws {
        // Only children of this server. Matching by name could end somebody's real SSH session.
        try Self.run("/usr/bin/pkill", ["-P", String(process.processIdentifier)])
    }

    /// How often somebody has logged in.
    var logins: Int {
        let log = (try? String(contentsOfFile: path("log"), encoding: .utf8)) ?? ""
        return log.components(separatedBy: "Accepted publickey").count - 1
    }

    func path(_ name: String) -> String { root.appending(path: name).path }

    private func write(_ text: String, to name: String) throws {
        try text.write(toFile: path(name), atomically: true, encoding: .utf8)
    }

    private static func run(_ tool: String, _ arguments: [String]) throws {
        let process = Process()
        process.executableURL = URL(filePath: tool)
        process.arguments = arguments
        try process.run()
        process.waitUntilExit()
    }
}

/// A window of the real app, connected to a test server.
final class TestApp {
    let server: TestServer
    let context: AppContext
    let secrets = MemorySecrets()
    let controller: BrowserWindowController
    var saved: SavedServer
    /// Files that would have been opened, and the apps that were asked for.
    private(set) var launched: [(file: URL, app: URL?)] = []
    /// What would be in the Trash.
    private(set) var trashed: [URL] = []
    /// What the user would have been told while in another app.
    private(set) var notices: [String] = []

    var window: NSWindow { controller.window! }
    var browser: Browser { controller.browser }
    var files: FileListViewController { controller.files }

    init(_ server: TestServer) throws {
        self.server = server
        Preferences.store = UserDefaults(suiteName: "StarportTests")!
        Preferences.store.removePersistentDomain(forName: "StarportTests")
        Preferences.open(nil)
        context = AppContext(
            folder: server.root.appending(path: "support"), secrets: secrets,
            sshConfig: server.path("ssh_config"))
        saved = SavedServer(name: "Test Server", host: "test")
        try context.servers.save(saved)
        controller = BrowserWindowController(app: context)
        Edit.quiet = .milliseconds(100)
        Edit.firstRetry = .milliseconds(300)
        QuickLook.pause = .milliseconds(50)
        adopt(context.edits)
        // Behind everything, to not get in the way of whoever is using this Mac.
        window.orderBack(nil)
    }

    deinit {
        MainActor.assumeIsolated {
            context.edits.stop()
            _ = context.drives.stop()
            context.connections.all.forEach(context.connections.close)
            controller.window?.sheets.forEach { controller.window?.endSheet($0) }
            controller.close()
            context.previews.removeAll()
        }
    }

    /// Keeps it from opening apps, and from filling the user's Trash.
    func adopt(_ edits: EditCenter) {
        let trash = server.root.appending(path: "trash")
        edits.launch = { [weak self] in self?.launched.append(($0, $1)) }
        edits.trash = { [weak self] file in
            let target = trash.appending(path: "\(UUID().uuidString)/\(file.lastPathComponent)")
            try FileManager.default.createDirectory(
                at: target.deletingLastPathComponent(), withIntermediateDirectories: true)
            try FileManager.default.moveItem(at: file, to: target)
            self?.trashed.append(target)
        }
        edits.notify = { [weak self] in self?.notices.append(EditStatus($0).title) }
    }

    /// The same, and nobody gets to see them.
    func adopt(_ drives: DriveCenter) {
        drives.isBrowsable = false
        drives.trash = context.edits.trash
        drives.notify = { [weak self] in self?.notices.append($0.title) }
    }

    func open(_ folder: String? = nil) async throws {
        browser.open(saved, folder: folder.map { RemotePath(server.files.appending(path: $0).path) })
        try await ready()
    }

    func ready() async throws {
        try await eventually("the folder is shown") {
            if case .failed(let error) = browser.state { throw error }
            if case .ready = browser.state { return !browser.isLoading }
            return false
        }
    }

    /// What the rows say, indented by how deep they are.
    var rows: [String] {
        (0..<files.outline.numberOfRows).map { row in
            let cell = files.outline.view(atColumn: 0, row: row, makeIfNecessary: true) as? NSTableCellView
            return String(repeating: "  ", count: files.outline.level(forRow: row)) + (cell?.textField?.stringValue ?? "?")
        }
    }

    func node(_ name: String, in list: FileListViewController? = nil) throws -> FileNode {
        let outline = (list ?? files).outline
        let nodes = (0..<outline.numberOfRows).compactMap { outline.item(atRow: $0) as? FileNode }
        return try #require(nodes.first { $0.item.name == name }, "no \(name) in \(nodes.map(\.item.name))")
    }

    func select(_ names: String...) throws {
        let rows = try names.map { files.outline.row(forItem: try node($0)) }
        files.outline.selectRowIndexes(IndexSet(rows), byExtendingSelection: false)
    }

    /// The sheet that is open, once there is one.
    func sheet() async throws -> NSWindow {
        try await eventually("a sheet appears") { window.attachedSheet != nil }
        return try #require(window.attachedSheet)
    }

    func sheetButton(_ title: String) throws -> NSButton {
        let buttons = window.attachedSheet?.all(NSButton.self) ?? []
        return try #require(buttons.first { $0.title == title }, "no “\(title)” among \(buttons.map(\.title))")
    }

    func press(_ title: String) async throws {
        let sheet = try await sheet()
        try sheetButton(title).performClick(nil)
        try await eventually("the sheet closes") { window.attachedSheet !== sheet }
    }
}

extension NSWindow {
    func all<T: NSView>(_ type: T.Type) -> [T] {
        func find(_ view: NSView) -> [T] {
            ((view as? T).map { [$0] } ?? []) + view.subviews.flatMap(find)
        }
        return contentView.map(find) ?? []
    }

    var text: String {
        all(NSTextField.self).filter { !$0.isHiddenOrHasHiddenAncestor }.map(\.stringValue)
            .joined(separator: "\n")
    }
}

/// Something being dragged over a view, without a mouse.
final class Drag: NSObject, NSDraggingInfo {
    let draggingPasteboard: NSPasteboard
    let draggingSource: Any?
    var draggingDestinationWindow: NSWindow? { nil }
    /// What is left of what the source allows by the keys that are held down.
    var draggingSourceOperationMask: NSDragOperation = [.copy, .move, .generic]
    var draggingLocation: NSPoint { .zero }
    var draggedImageLocation: NSPoint { .zero }
    var draggedImage: NSImage? { nil }
    var draggingSequenceNumber: Int { 1 }
    var draggingFormation = NSDraggingFormation.default
    var animatesToDestination = false
    var numberOfValidItemsForDrop = 1
    var springLoadingHighlight: NSSpringLoadingHighlight { .none }

    init(_ contents: [any NSPasteboardWriting] = [], from source: Any? = nil) {
        draggingPasteboard = .withUniqueName()
        draggingPasteboard.writeObjects(contents)
        draggingSource = source
    }

    func slideDraggedImage(to screenPoint: NSPoint) {}
    func resetSpringLoading() {}
    func enumerateDraggingItems(
        options: NSDraggingItemEnumerationOptions, for view: NSView?, classes: [AnyClass],
        searchOptions: [NSPasteboard.ReadingOptionKey: Any],
        using block: (NSDraggingItem, Int, UnsafeMutablePointer<ObjCBool>) -> Void
    ) {}
}

extension TestApp {
    /// Drops on a row, or on the empty space below, perhaps in another window. Returns what the pointer would
    /// have promised.
    @discardableResult
    func drop(
        _ drag: Drag, on name: String? = nil, in other: BrowserWindowController? = nil
    ) throws -> NSDragOperation {
        let files = other?.files ?? files
        let target = try name.map { try node($0, in: files) }
        let list = files.outline
        let operation = files.outlineView(
            list, validateDrop: drag, proposedItem: target, proposedChildIndex: NSOutlineViewDropOnItemIndex)
        if !operation.isEmpty {
            // Validation retargets from files to the folder they are in.
            let folder = target?.item.isFolder == true ? target : target?.parent === files.root ? nil : target?.parent
            #expect(files.outlineView(list, acceptDrop: drag, item: folder, childIndex: NSOutlineViewDropOnItemIndex))
        }
        return operation
    }

    /// Picks up rows, as the mouse would.
    func pickUp(_ names: String...) throws -> [any NSPasteboardWriting] {
        let nodes = try names.map { try node($0) }
        let writers = nodes.compactMap { files.outlineView(files.outline, pasteboardWriterForItem: $0) }
        files.outlineView(
            files.outline, draggingSession: NSDraggingSession(), willBeginAt: .zero, forItems: nodes)
        return writers
    }
}

// What tests that both apps have in common need.
extension TestApp {
    static func start(_ files: [String: String] = [:], isKnown: Bool = true) async throws -> TestApp {
        let server = try await TestServer(isKnown: isKnown)
        for (name, contents) in files { try server.add(name, contents) }
        return try TestApp(server)
    }

    var listed: [String] { get throws { rows.map { $0.trimmingCharacters(in: .whitespaces) } } }

    /// Another app for the same server, with somebody else to ask.
    func context(asking dialogs: any Dialogs) -> AppContext {
        AppContext(
            folder: server.root.appending(path: "other"), secrets: secrets, sshConfig: server.path("ssh_config"),
            dialogs: dialogs)
    }

    /// Whether nothing is being asked.
    var isUndisturbed: Bool { window.attachedSheet == nil }
}

extension AppTests {
    /// An app that shows a folder with these files.
    static func app(_ files: [String: String]) async throws -> TestApp {
        let app = try await TestApp.start(files)
        try await app.open()
        return app
    }

    static func app(_ names: String...) async throws -> TestApp {
        try await app(Dictionary(uniqueKeysWithValues: names.map { ($0, "") }))
    }
}

extension ServerSheetController {
    func choose(_ title: String, in menu: NSPopUpButton) {
        menu.selectItem(withTitle: title)
        menu.sendAction(menu.action, to: menu.target)
        view.window?.layoutIfNeeded()
    }

    func type(_ text: String, into field: NSTextField) {
        field.stringValue = text
        controlTextDidChange(Notification(name: NSControl.textDidChangeNotification, object: field))
    }
}
