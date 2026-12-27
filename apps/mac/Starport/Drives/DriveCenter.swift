import AppKit
import CryptoKit
import StarportCore

/// Shows every server in Finder for as long as it is connected.
final class DriveCenter {
    static let didChange = Notification.Name("DriveCenterDidChange")
    static let didProgress = Notification.Name("DriveCenterDidProgress")

    /// Those that are connected, and those that were not done when they still were.
    private(set) var drives: [ServerDrive] = []
    private unowned let app: AppContext
    private let folder: URL
    /// Keeps others from cleaning up after us while we are still here.
    private var claim: Task<(String, DriveFolder?), Never>?
    /// Those that are just being put away.
    private var endings: [ObjectIdentifier: (server: SavedServer, task: Task<Void, Never>)] = [:]
    private let observers = Observers()
    /// Whether servers were wanted in Finder when we last looked.
    private var mountedServers = false
    private var unmountObserver: (any NSObjectProtocol)?
    private lazy var heartbeat = Heartbeat("Uploading files from Finder") { [weak self] in
        self?.drives.forEach { if $0.isUploading { $0.update() } }
        NotificationCenter.default.post(name: Self.didProgress, object: self)
    }
    private let notices = Notices()

    // Tests do these their own way.
    var isBrowsable = true
    var trash: (URL) throws -> Void = { try FileManager.default.trashItem(at: $0, resultingItemURL: nil) }
    lazy var notify: (DriveStatus) -> Void = { [notices] in
        notices.post(id: UUID(), title: $0.title, body: $0.detail)
    }

    /// Only does something once it is started. The Shortcuts app and tests have no use for it.
    init(app: AppContext, folder: URL) {
        self.app = app
        self.folder = folder
    }

    func start() {
        guard claim == nil else { return }
        mountedServers = Preferences.mountsServers
        // Not indexed by Spotlight, which would download everything.
        let mounts = folder.appending(path: "Volumes.noindex").path
        claim = Task {
            do {
                return (mounts, try await cancellable { try await claimDriveFolder(folder: mounts, cancellation: $0) })
            } catch {
                if !error.isCancellation { NSLog("Cannot use %@ for drives: %@", mounts, "\(error)") }
                return (mounts, nil)
            }
        }
        observers.observe(Connection.didChangeState) { [weak self] notification in
            guard let self, let connection = notification.object as? Connection else { return }
            connected(connection)
            // It may have another name or start folder now.
            for drive in drives where drive.connection === connection { Task { await drive.renew() } }
        }
        observers.observe(Connections.didChange, from: app.connections) { [weak self] notification in
            guard let self, let closed = notification.userInfo?["closed"] as? Connection else { return }
            for drive in drives where drive.connection === closed { disconnect(drive) }
        }
        observers.observe(Preferences.didChange) { [weak self] _ in self?.preferencesChanged() }
        observers.observe(AppContext.networkDidChange, from: app) { [weak self] _ in
            self?.drives.forEach { $0.tryAgain(evenStuck: false) }
        }
        observers.observe(Connection.didChangeFolder) { [weak self] notification in
            guard let self, notification.userInfo?[Connection.byDriveKey] == nil,
                let folder = notification.userInfo?[Connection.folderKey] as? RemotePath,
                let drive = drives.first(where: { $0.connection === notification.object as? Connection }),
                let place = drive.url(for: folder, isFolder: true)
            else { return }
            // Otherwise it only looks again when the user goes there.
            NSWorkspace.shared.noteFileSystemChanged(place.path)
        }
        unmountObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didUnmountNotification, object: nil, queue: .main
        ) { [weak self] notification in
            let place = notification.userInfo?[NSWorkspace.volumeURLUserInfoKey] as? URL
            MainActor.assumeIsolated {
                // This comes late, and there may be another one in the same place by now.
                guard let self, let place, !Self.isMounted(place) else { return }
                self.drives.first { $0.place != nil && $0.place?.path == place.path }?.ejected()
            }
        }
        app.connections.all.forEach(connected)
        resumeUploads()
    }

    /// Without a look at the place itself, as macOS may ask the user whether that is all right.
    static func isMounted(_ place: URL) -> Bool {
        var count = getfsstat(nil, 0, MNT_NOWAIT)
        guard count > 0 else { return false }
        var all = [Darwin.statfs](repeating: .init(), count: Int(count) + 4)
        count = getfsstat(&all, Int32(all.count * MemoryLayout<Darwin.statfs>.stride), MNT_NOWAIT)
        return all.prefix(max(0, Int(count))).contains { one in
            let path = withUnsafeBytes(of: one.f_mntonname) { String(decoding: $0.prefix { $0 != 0 }, as: UTF8.self) }
            return URL(filePath: path).path == place.path
        }
    }

    /// Where to mount, once whatever was left there is gone.
    func mounts() async -> String {
        await claim?.value.0 ?? folder.appending(path: "Volumes.noindex").path
    }

    // MARK: Servers

    private func drive(for connection: Connection) -> ServerDrive {
        if let known = drives.first(where: { $0.connection === connection }) { return known }
        // This one goes on with what the last one has left.
        drives.removeAll {
            $0.isDisconnected && $0.connection.server.isSameConnection(as: connection.server)
        }
        let place = storages(for: connection.server)
        // Until that is over, what it has left is not free.
        let endings = endings.values.filter { storages(for: $0.server) == place }.map(\.task)
        let new = ServerDrive(connection, center: self, after: endings)
        drives.append(new)
        return new
    }

    private func connected(_ connection: Connection) {
        guard claim != nil, connection.isEstablished, app.connections.all.contains(where: { $0 === connection }),
            !drives.contains(where: { $0.connection === connection })
        else { return }
        if Preferences.mountsServers {
            let drive = drive(for: connection)
            Task {
                await drive.mount()
                // Not if it was only for something that goes on in the background.
                guard Preferences.settings.drives == .mountAndOpen, isBrowsable, drive.place != nil,
                    BrowserWindowController.isShowing(connection)
                else { return }
                // There may be a lot above it that means nothing to the user.
                let start = try? await connection.startFolder()
                try? await reveal([], in: start, on: connection)
            }
        } else if hasLeftovers(connection.server) {
            // They were promised to be uploaded, whether anybody wants to see the server in Finder or not.
            let drive = drive(for: connection)
            Task { await drive.resume() }
        }
    }

    private func disconnect(_ drive: ServerDrive) {
        guard endings[ObjectIdentifier(drive)] == nil else { return }
        let task = Task {
            await drive.close()
            endings[ObjectIdentifier(drive)] = nil
            if drive.report.files.isEmpty { drives.removeAll { $0 === drive } }
            changed()
        }
        endings[ObjectIdentifier(drive)] = (drive.connection.server, task)
    }

    private func preferencesChanged() {
        // Others are of no interest, and what the user has ejected or opened since stays that way.
        guard Preferences.mountsServers != mountedServers else { return }
        mountedServers = Preferences.mountsServers
        if mountedServers {
            app.connections.all.forEach(connected)
            drives.forEach { drive in Task { await drive.mount() } }
        } else {
            for drive in drives { Task { await drive.unmount() } }
        }
    }

    /// Shows what is at `paths` in Finder, or else what is in `folder`.
    func reveal(_ paths: [RemotePath], in folder: RemotePath?, on connection: Connection) async throws {
        guard let drive = try await mounted(connection), let place = drive.place else { return }
        let files = paths.compactMap { drive.url(for: $0, isFolder: false) }
        if files.isEmpty {
            NSWorkspace.shared.open(folder.flatMap { drive.url(for: $0, isFolder: true) } ?? place)
        } else {
            NSWorkspace.shared.activateFileViewerSelecting(files)
        }
    }

    /// Opens folders in an app that works with whole folders. It uses them like any others on this Mac.
    func open(_ folders: [RemotePath], on connection: Connection, with app: URL) async throws {
        guard let drive = try await mounted(connection) else { return }
        let places = folders.compactMap { drive.url(for: $0, isFolder: true) }
        guard !places.isEmpty else { return }
        try await NSWorkspace.shared.open(places, withApplicationAt: app, configuration: .init())
    }

    private func mounted(_ connection: Connection) async throws -> ServerDrive? {
        let drive = drive(for: connection)
        await drive.mount()
        if case .failed(let error) = drive.state { throw error }
        return drive.place == nil ? nil : drive
    }

    // MARK: From one start to the next

    /// The same for the same server, whatever it is called and wherever it starts. There are several as
    /// only one drive can use each.
    func storages(for server: SavedServer) -> [URL] {
        let address = server.serverAddress
        let port = server.port ?? server.kind.defaultPort
        var identity = [server.kind.rawValue, address.user, address.host, String(port), address.region ?? ""]
        // Private networks often use the same names for different servers.
        // Where they are counts, as a saved one may be changed to be another server.
        let jumps = (try? address.routedJumps(known: app.servers.known)) ?? address.jumps
        identity += jumps.flatMap {
            [$0.server ?? "", $0.host, $0.port.map(String.init) ?? "", $0.user, $0.sshKey ?? ""]
        }
        let digest = SHA256.hash(data: Data(identity.joined(separator: "\n").utf8))
        let name = digest.prefix(10).map { String(format: "%02x", $0) }.joined()
        return (1...3).map { folder.appending(path: "Drives/\(name)-\($0)", directoryHint: .isDirectory) }
    }

    /// In the order in which to try them. Those with something left to upload come first, or else nobody
    /// would ever get to it.
    func storagesToUse(for server: SavedServer) -> [URL] {
        let all = storages(for: server)
        return all.filter(hasLeftovers) + all.filter { !hasLeftovers($0) }
    }

    func hasLeftovers(_ storage: URL) -> Bool {
        let files = (try? FileManager.default.contentsOfDirectory(atPath: storage.path)) ?? []
        return files.contains { $0.hasSuffix(".json") }
    }

    private func hasLeftovers(_ server: SavedServer) -> Bool { storages(for: server).contains(where: hasLeftovers) }

    /// Connects to the servers that do not have everything yet.
    private func resumeUploads() {
        for server in app.servers.servers {
            guard hasLeftovers(server), let connection = try? app.connections.open(server)
            else { continue }
            Task { _ = try? await connection.session.home() }
        }
    }

    /// Before quitting. Nothing is lost by it. Returns whether there is something to wait for.
    func stop() -> Task<Void, Never>? {
        for drive in drives where !drive.isDisconnected { disconnect(drive) }
        heartbeat.isRunning = false
        let endings = endings.values.map(\.task)
        guard !endings.isEmpty else { return nil }
        return Task { for ending in endings { await ending.value } }
    }

    // MARK: Following

    var unsent: [String] {
        drives.filter { !$0.isDisconnected }.flatMap { $0.unsent.map(\.path.displayName) }
    }

    /// Everything there is something to say about.
    var statuses: [DriveStatus] { drives.flatMap(DriveStatus.all) }

    /// Files about which the user can do something.
    var stuckCount: Int { drives.reduce(0) { $0 + ($1.isDisconnected ? 0 : $1.stuck.count) } }

    func clearFinished() {
        drives.forEach { $0.forgetKeptBoth() }
        drives.removeAll(where: \.isDisconnected)
        changed()
    }

    func changed() {
        heartbeat.isRunning = drives.contains(where: \.isUploading)
        app.updateBadge()
        NotificationCenter.default.post(name: Self.didChange, object: self)
    }

    func tell(_ status: DriveStatus) { notify(status) }
}
