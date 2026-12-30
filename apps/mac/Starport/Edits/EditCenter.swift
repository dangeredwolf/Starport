import AppKit
import StarportCore

/// The files from servers that are open in other apps, including those from before Starport was last
/// quit.
final class EditCenter {
    static let didChange = Notification.Name("EditCenterDidChange")
    static let didProgress = Notification.Name("EditCenterDidProgress")

    /// Nothing tells when an app closes a file. So files stay for a while after they were last
    /// opened or saved. An app that still has one open after that can no longer save it, and says so.
    static let shelfLife = TimeInterval(3 * 24 * 60 * 60)

    /// The one opened last comes first.
    private(set) var edits: [Edit] = []
    /// Uploads that were told to stop still say so when they have, by which time this may be gone.
    private weak var app: AppContext?
    private let folder: URL
    private var watcher: FolderWatcher?
    private let observers = Observers()
    private lazy var heartbeat = Heartbeat("Uploading edited files") { [weak self] in
        NotificationCenter.default.post(name: Self.didProgress, object: self)
    }
    private var activity: (any NSObjectProtocol)?
    private let notices = Notices()
    private let sweeper = Sweeper()

    // Tests do these their own way.
    var launch: (_ file: URL, _ app: URL?) async throws -> Void = Editors.open
    var trash: (URL) throws -> Void = { try FileManager.default.trashItem(at: $0, resultingItemURL: nil) }
    lazy var notify: (_ edit: Edit) -> Void = { [notices] in notices.post(about: $0) }

    init(app: AppContext, folder: URL) {
        self.app = app
        self.folder = folder
        sweeper.onSweep = { [weak self] in self?.tidy() }
        observers.observe(Connection.didMove) { [weak self] notification in
            guard let self, let connection = notification.object as? Connection,
                let old = notification.userInfo?[Connection.folderKey] as? RemotePath,
                let new = notification.userInfo?[Connection.targetKey] as? RemotePath,
                let isFolder = notification.userInfo?[Connection.isFolderKey] as? Bool
            else { return }
            for edit in edits where edit.copy.server.isSameConnection(as: connection.server) {
                edit.moved(from: old, to: new, isFolder: isFolder)
            }
        }
        observers.observe(Connection.didChangeState) { [weak self] notification in
            guard let self, let connection = notification.object as? Connection else { return }
            for edit in edits where edit.copy.server.isSameConnection(as: connection.server) {
                edit.tryAgainIfWaiting()
            }
        }
        observers.observe(Connections.didChange, from: app.connections) { [weak self] notification in
            guard let self, let closed = notification.userInfo?["closed"] as? Connection else { return }
            edits.forEach { $0.disconnected(closed) }
        }
        observers.observe(AppContext.networkDidChange, from: app) { [weak self] _ in
            self?.edits.forEach { $0.tryAgainIfWaiting() }
        }
    }

    // MARK: Opening

    /// Opens a file from a server in another app. Without one, in what suits it best.
    func open(_ path: RemotePath, named name: String, on connection: Connection, with app: URL? = nil) async throws {
        let sudo = connection.ordinary == nil ? nil : connection
        let edit = edits.first {
            $0.sudoConnection === sudo && $0.path == path && $0.copy.server.isSameConnection(as: connection.server)
        }
        if let edit {
            try await edit.prepare()
            try await launch(edit.file, app)
            return
        }
        clearShelf()
        let new = try add(WorkingCopy(of: path, named: name, on: connection.server))
        new.sudoConnection = sudo
        do {
            try await new.prepare()
        } catch {
            // Unless someone else opened it, too, and is luckier.
            if new.copy.digest == nil { remove(new) }
            throw error
        }
        try await launch(new.file, app)
    }

    private func add(_ copy: WorkingCopy) throws -> Edit {
        // These files may be private, and other users of this Mac may be curious.
        let own = folder.appending(path: copy.id.uuidString)
        try FileManager.default.createDirectory(
            at: own, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let edit = Edit(copy, in: own, center: self)
        edits.insert(edit, at: 0)
        watch()
        return edit
    }

    private func watch() {
        guard watcher == nil else { return }
        watcher = FolderWatcher(folder) { [weak self] in self?.look() }
        // Starport is in the background while files are edited. That is no time for a nap.
        activity = ProcessInfo.processInfo.beginActivity(
            options: .userInitiatedAllowingIdleSystemSleep, reason: "Waiting for files to be saved")
    }

    private func look() {
        edits.forEach { $0.look() }
    }

    func connection(to server: SavedServer) throws -> Connection {
        guard let app else { throw CancellationError() }
        return try app.connections.reopen(server)
    }

    // MARK: From one start to the next

    /// Picks up what was left when Starport was last quit.
    func restore() {
        let folders = try? FileManager.default.contentsOfDirectory(
            at: folder, includingPropertiesForKeys: nil, options: .skipsHiddenFiles)
        for folder in folders ?? [] {
            do {
                let copy = try WorkingCopy.load(from: folder)
                edits.append(Edit(copy, in: folder, center: self))
            } catch CocoaError.fileReadNoSuchFile {
                // Starport was quit while downloading it.
                try? FileManager.default.removeItem(at: folder)
            } catch {
                // It may still contain somebody's work.
                NSLog("Cannot read the record in %@: %@", folder.path, "\(error)")
            }
        }
        guard !edits.isEmpty else { return }
        edits.sort { $0.copy.used > $1.copy.used }
        watch()
        look()
        Task {
            // Only once it is clear which of them were changed.
            try? await Task.sleep(for: Edit.quiet * 5)
            clearShelf()
        }
    }

    private func clearShelf() {
        for edit in edits where !edit.isUnsent && edit.copy.used.timeIntervalSinceNow < -Self.shelfLife {
            if case .settled = edit.state { remove(edit) }
        }
    }

    /// Lets go of a file. What is in it goes to the Trash if it is not on the server.
    func remove(_ edit: Edit, discardingChanges: Bool = false, in window: NSWindow? = nil) {
        edit.stop()
        do {
            if discardingChanges {
                try edit.trashChanges()
            } else if edit.copy.digest != nil, edit.copy.hasCompany(in: edit.folder) {
                try trash(edit.folder.appending(path: edit.copy.file).deletingLastPathComponent())
            }
            try FileManager.default.removeItem(at: edit.folder)
            edits.removeAll { $0 === edit }
        } catch {
            if let window { NSAlert(error: error).beginSheetModal(for: window) }
            NSLog("Cannot remove %@: %@", edit.folder.path, "\(error)")
        }
        changed(edit)
    }

    /// Before quitting. Nothing is lost by it.
    func stop() {
        edits.forEach { $0.stop() }
        watcher?.stop()
        watcher = nil
        heartbeat.isRunning = false
        activity.map(ProcessInfo.processInfo.endActivity)
        activity = nil
    }

    // MARK: Following

    var unsent: [Edit] { edits.filter(\.isUnsent) }

    /// Those that there is something to say about.
    var noteworthy: [Edit] { edits.filter(\.isNoteworthy) }

    func clearFinished() {
        edits.forEach { $0.forgetUpload() }
        post()
    }

    func changed(_ edit: Edit) {
        heartbeat.isRunning = edits.contains { $0.job != nil }
        if !edit.needsAttention { notices.withdraw(edit) }
        app?.updateBadge()
        post()
        tidy()
    }

    /// What has arrived leaves the list like any other transfer. The file itself stays.
    private func tidy() {
        let done = edits.filter { $0.uploaded != nil && $0.job == nil && !$0.needsAttention }
        let old = sweeper.sweep(done) { edit in
            edit.uploaded.map { ContinuousClock.now + .seconds($0.timeIntervalSinceNow) }
        }
        guard !old.isEmpty else { return }
        old.forEach { $0.forgetUpload() }
        post()
    }

    private func post() {
        NotificationCenter.default.post(name: Self.didChange, object: self)
    }

    /// Where to ask about an edit.
    func window(for edit: Edit) -> NSWindow? {
        BrowserWindowController.window(
            for: app?.connections.all.first { $0.server.isSameConnection(as: edit.copy.server) })
    }

    /// The user is probably looking at another app, and believes that the file is saved.
    func complain(about edit: Edit) {
        notify(edit)
        if edit.needsDecision { edit.ask() }
    }
}

extension Edit {
    /// What is going on right now, for as long as there is progress to report.
    var job: Job? {
        switch state {
        case .opening(let job): job
        case .uploading(let job): job
        case .settled, .checking, .waiting, .conflict, .refused: nil
        }
    }

    /// Something that was saved is not on the server, and will not be there any moment.
    var needsAttention: Bool {
        switch state {
        case .waiting, .conflict, .refused: true
        // Another try is not yet a success.
        case .checking, .uploading: failures > 0
        case .opening, .settled: false
        }
    }

    /// Waiting does not help.
    var needsDecision: Bool {
        switch state {
        case .conflict, .refused: true
        case .waiting, .opening, .settled, .checking, .uploading: false
        }
    }

    /// Merely having been opened is not news.
    var isNoteworthy: Bool { job != nil || needsAttention || uploaded != nil }
}
