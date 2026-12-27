import AppKit
import StarportCore

/// One server in Finder. The core does the work, see `starport-drive`.
final class ServerDrive {
    enum State {
        case starting
        case mounted(URL)
        /// Not in Finder, because the user has put it away there. Still uploads what is left.
        case ejected
        case failed(any Error)
        case disconnected
    }

    let connection: Connection
    private(set) var state = State.starting
    /// What the server does not have yet.
    private(set) var report = DriveReport(files: [], bytes: 0, bytesDone: 0)
    /// Files that somebody else has changed as well, and what ours are called now.
    private(set) var keptBoth: [(file: RemotePath, copy: RemotePath)] = []

    private unowned let center: DriveCenter
    private var drive: Drive?
    /// Others with something left to upload from before, which are never mounted.
    private var extras: [Drive] = []
    /// The server as it was when `drive` was started, and when it was mounted.
    private var started: SavedServer?
    private var mounted: SavedServer?
    /// Mounting and unmounting take a while, and only one of them can go on at a time.
    private var work: Task<Void, Never>?
    private var isUpdating = false

    /// Does nothing before `endings` are over.
    init(_ connection: Connection, center: DriveCenter, after endings: [Task<Void, Never>]) {
        self.connection = connection
        self.center = center
        if !endings.isEmpty { work = Task { for ending in endings { await ending.value } } }
    }

    private var allDrives: [Drive] { (drive.map { [$0] } ?? []) + extras }

    var place: URL? {
        if case .mounted(let place) = state { place } else { nil }
    }

    var isDisconnected: Bool {
        if case .disconnected = state { true } else { false }
    }

    // MARK: Finder

    func mount() async {
        await inTurn { [self] in
            guard !isDisconnected else { return }
            if place == nil { await mountInTurn() } else { await renewInTurn() }
        }
    }

    /// Mounts it again if the user calls the server something else by now, or starts in another folder.
    func renew() async {
        await inTurn { [self] in await renewInTurn() }
    }

    private func renewInTurn() async {
        let server = connection.server
        guard let place, let drive, mounted?.title != server.title || started?.folder != server.folder
        else { return }
        // Before it is gone, or else that would look as if the user had ejected it.
        show(.starting)
        do {
            try await drive.unmount(force: false)
        } catch {
            // Some app has a file open there, which matters more. There will be another time.
            show(.mounted(place))
            return
        }
        await mountInTurn()
    }

    private func mountInTurn() async {
        show(.starting)
        do {
            let drive = try await startedDrive()
            let folder = await center.mounts()
            // What was started is put away by whoever has disconnected.
            guard !isDisconnected else { return }
            let server = connection.server
            let place = try await drive.mount(folder: folder, title: server.title, isBrowsable: center.isBrowsable)
            mounted = server
            // Disconnecting in the meantime comes after this, and takes care of it.
            show(.mounted(URL(filePath: place, directoryHint: .isDirectory)))
        } catch {
            show(.failed(error))
        }
    }

    /// Goes on with what is left to upload, without showing the server in Finder.
    func resume() async {
        await inTurn { [self] in
            guard drive == nil, !isDisconnected else { return }
            show(.starting)
            do {
                _ = try await startedDrive()
                show(.ejected)
            } catch {
                show(.failed(error))
            }
        }
    }

    private func startedDrive() async throws -> Drive {
        let server = connection.server
        if let drive {
            if started?.folder == server.folder { return drive }
            // The new one goes on with what this one has left.
            closeAll()
        }
        let listener = DriveListener { [weak self] in self?.heard($0) }
        let start = { [connection] (storage: URL) in
            try await cancellable {
                try await connection.session.startDrive(
                    start: server.folder, storage: storage.path, observer: listener, cancellation: $0)
            }
        }
        let storages = center.storagesToUse(for: server)
        let (drive, index) = try await storages.firstFree(start)
        self.drive = drive
        started = server
        // Whatever is left elsewhere has to arrive as well, but only one of them is needed in Finder.
        for storage in storages.dropFirst(index + 1) where !isDisconnected && center.hasLeftovers(storage) {
            do {
                extras.append(try await start(storage))
            } catch let error as StarportError where error.kind == .alreadyExists {
                // Someone else takes care of it.
            } catch {
                NSLog("Cannot go on with the uploads in %@: %@", storage.path, "\(error)")
            }
        }
        update()
        return drive
    }

    private func closeAll() {
        allDrives.forEach { $0.close() }
        drive = nil
        extras = []
    }

    /// Somebody has put it away in Finder.
    func ejected() {
        guard place != nil else { return }
        show(.ejected)
        Task { await inTurn { [self] in try? await drive?.unmount(force: false) } }
    }

    /// Puts it away, but goes on with uploading.
    func unmount() async {
        await inTurn { [self] in
            guard let drive, place != nil, !Preferences.mountsServers else { return }
            await Self.unmount(drive)
            show(.ejected)
        }
    }

    /// Before the connection goes away, or right after. What was not uploaded is kept for the next time.
    func close() async {
        guard !isDisconnected else { return }
        update()
        show(.disconnected)
        await inTurn { [self] in
            guard let drive else { return }
            await Self.unmount(drive)
            report = combinedReport()
            closeAll()
            center.changed()
        }
    }

    private static func unmount(_ drive: Drive) async {
        do {
            try await drive.unmount(force: false)
        } catch {
            // Some app has a file open there. It would have to do without the server anyway.
            do { try await drive.unmount(force: true) } catch { NSLog("A drive stays: %@", "\(error)") }
        }
    }

    private func inTurn(_ step: @escaping () async -> Void) async {
        let previous = work
        let next = Task {
            await previous?.value
            await step()
        }
        work = next
        await next.value
    }

    private func show(_ state: State) {
        // There is no way back from that.
        guard !isDisconnected else { return }
        self.state = state
        center.changed()
    }

    /// Where something on the server is in Finder. What is outside of the folder that the drive shows is
    /// there as well, just not listed.
    func url(for path: RemotePath, isFolder: Bool) -> URL? {
        guard let place, let drive else { return nil }
        let root = drive.folder()
        let isInside = path.isInside(root)
        // Names on servers do not have to be text.
        var bytes = Data((place.path + (isInside ? "/" : "/.server/")).utf8)
        bytes += path.bytes.dropFirst(isInside ? root.bytes.count : 0).drop { $0 == UInt8(ascii: "/") }
        bytes.append(0)
        return bytes.withUnsafeBytes { buffer in
            URL(
                fileURLWithFileSystemRepresentation: buffer.baseAddress!.assumingMemoryBound(to: CChar.self),
                isDirectory: isFolder, relativeTo: nil)
        }
    }

    // MARK: Files on their way

    private func heard(_ event: DriveListener.Event) {
        switch event {
        case .folderChanged(let folder): connection.changedByDrive(folder)
        case .moved(let old, let new, let isFolder): connection.movedByDrive(old, to: new, isFolder: isFolder)
        case .statusChanged:
            // There may be thousands of these when copying a folder.
            guard !isUpdating else { return }
            isUpdating = true
            Task {
                try? await Task.sleep(for: .milliseconds(200))
                isUpdating = false
                update()
            }
        case .keptBoth(let file, let copy):
            keptBoth.append((file, copy))
            center.tell(DriveStatus(self, .keptBoth(file, copy)))
            center.changed()
        }
    }

    func update() {
        guard drive != nil else { return }
        let known = stuck
        report = combinedReport()
        for file in stuck where !known.contains(where: { Self.isSame($0, file) }) {
            center.tell(DriveStatus(self, .stuck(file)))
        }
        center.changed()
    }

    private func combinedReport() -> DriveReport {
        let reports = allDrives.map { $0.report() }
        if reports.count == 1 { return reports[0] }
        return DriveReport(
            files: reports.flatMap(\.files).sorted { $0.path.bytes.lexicographicallyPrecedes($1.path.bytes) },
            bytes: reports.reduce(0) { $0 + $1.bytes }, bytesDone: reports.reduce(0) { $0 + $1.bytesDone })
    }

    /// Each drive counts for itself, so the number alone does not tell.
    private static func isSame(_ one: DriveFile, _ other: DriveFile) -> Bool {
        one.id == other.id && one.path == other.path
    }

    private func owner(of file: DriveFile) -> Drive? {
        let drives = allDrives
        if drives.count < 2 { return drives.first }
        return drives.first { $0.report().files.contains { Self.isSame($0, file) } }
    }

    /// What the server does not have at this very moment. `report` may be a little behind.
    var unsent: [DriveFile] { (drive == nil ? report : combinedReport()).files }

    var stuck: [DriveFile] { report.files.filter(\.isStuck) }

    var isUploading: Bool { !isDisconnected && report.files.contains { !$0.isStuck } }

    func tryAgain(evenStuck: Bool) {
        if case .failed = state, evenStuck {
            Task { if Preferences.mountsServers { await mount() } else { await resume() } }
        }
        allDrives.forEach { $0.retry(evenStuck: evenStuck) }
        // If it does not help, that is news.
        update()
    }

    func forgetKeptBoth() { keptBoth = [] }

    func save(_ file: DriveFile, to target: URL) async throws {
        guard let drive = owner(of: file) else { throw CancellationError() }
        // The one who wants it there has agreed to replace what is there. If this fails, it stays.
        let folder = try FileManager.default.url(
            for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: target, create: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let copy = folder.appending(path: target.lastPathComponent)
        try await drive.export(id: file.id, to: copy.path)
        _ = try FileManager.default.replaceItemAt(target, withItemAt: copy)
    }

    /// Goes back to what the server has. Ours goes to the Trash.
    func discard(_ file: DriveFile) async throws {
        guard let drive = owner(of: file) else { throw CancellationError() }
        let folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let copy = folder.appending(path: localName(name: file.path.name() ?? Data()))
        try await drive.export(id: file.id, to: copy.path)
        try center.trash(copy)
        try await drive.discard(id: file.id)
        update()
    }
}

/// Passes on what the core says, which it does in its own threads.
nonisolated private final class DriveListener: DriveObserver {
    enum Event: Sendable {
        case folderChanged(RemotePath)
        case moved(RemotePath, RemotePath, isFolder: Bool)
        case statusChanged
        case keptBoth(RemotePath, RemotePath)
    }

    private let handler: @MainActor @Sendable (Event) -> Void

    init(_ handler: @escaping @MainActor @Sendable (Event) -> Void) { self.handler = handler }

    private func tell(_ event: Event) {
        // In order, unlike tasks.
        DispatchQueue.main.async { [handler] in MainActor.assumeIsolated { handler(event) } }
    }

    func folderChanged(folder: RemotePath) { tell(.folderChanged(folder)) }
    func moved(from: RemotePath, to: RemotePath, isFolder: Bool) { tell(.moved(from, to, isFolder: isFolder)) }
    func statusChanged() { tell(.statusChanged) }
    func keptBoth(file: RemotePath, copy: RemotePath) { tell(.keptBoth(file, copy)) }
}

private extension [URL] {
    /// Two servers in the list may lead to the same place, and another Starport may be running.
    func firstFree(_ start: (URL) async throws -> Drive) async throws -> (Drive, index: Int) {
        for (index, storage) in enumerated() {
            do {
                return (try await start(storage), index)
            } catch let error as StarportError where error.kind == .alreadyExists && index < count - 1 {}
        }
        throw CancellationError()
    }
}
