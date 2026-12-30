import Foundation
import StarportCore
import os

/// All transfers. The core keeps those that go on after the app was closed. Deleting things and whatever is done
/// as root end with the app, as nobody should do those over because of a list. So does what other apps ask for.
final class TransferCenter {
    /// Transfers were added or removed, or something about one of them is different.
    static let didChange = Notification.Name("TransferCenterDidChange")
    static let didProgress = Notification.Name("TransferCenterDidProgress")
    /// One ended with something left undone. The object is the transfer.
    static let didFail = Notification.Name("TransferCenterDidFail")
    /// One has done all it was meant to. The object is the transfer.
    static let didFinish = Notification.Name("TransferCenterDidFinish")

    /// What is going on comes first, then what is next, and then what is over, with the latest first.
    private(set) var transfers: [Transfer] = []
    private unowned let app: AppContext
    private let queue: TransferQueue
    /// What there is to say here about those in the queue.
    private var queued: [UInt64: Transfer] = [:]
    /// Those that end with the app, latest first.
    private var direct: [Transfer] = []
    private var isStopping = false
    private lazy var heartbeat = Heartbeat("Transferring files") { [weak self] in self?.tick() }
    /// Folders on servers that need to be looked at again.
    private var changed: [(connection: Connection, folder: RemotePath)] = []
    private var lastReport = ContinuousClock.now
    private let sweeper = Sweeper()
    private let observers = Observers()

    /// Without a `folder`, nothing is kept. The system may move `roots` to another place between two launches.
    init(app: AppContext, folder: URL?, roots: [TransferRoot] = []) {
        self.app = app
        let host = Host()
        queue = TransferQueue(
            folder: folder?.path, roots: roots, staging: Staging.home.path, settings: Preferences.settings, host: host)
        host.center = self
        #if MAC_APP_STORE
        if folder != nil {
            Task { [weak self] in
                guard let self, await queue.baggage() != nil, !isStopping else { return }
                SandboxAccess.current?.retainTransfers(Set(queue.transfers().map { $0.id() }))
            }
        }
        #endif
        sweeper.onSweep = { [weak self] in self?.tidy() }
        observers.observe(Preferences.didChange) { [weak self] _ in
            self?.queue.useSettings(settings: Preferences.settings)
        }
    }

    var active: [Transfer] { transfers.filter(\.isActive) }
    var progress: TransferProgress { overallProgress(all: active.map(\.progress.totals)) }

    // MARK: Starting

    /// Call `ready` once everything was added. If it `endsWithApp`, somebody waits for it who is not going to be
    /// there later.
    func begin(
        _ direction: Transfer.Direction, from source: Connection? = nil, connection: Connection, place: String,
        endsWithApp: Bool = false
    ) -> Transfer {
        let transfer: Transfer
        if endsWithApp || direction == .delete || connection.ordinary != nil || source?.ordinary != nil {
            transfer = Transfer(direction, from: source, connection: connection, place: place)
            transfer.onItemEnd = { [weak self, unowned transfer] item in
                self?.ended(item, of: transfer, isOver: !transfer.isActive)
            }
            direct.insert(transfer, at: 0)
        } else {
            transfer = Transfer(
                queue.begin(direction: direction, place: place, server: end(connection), source: source.map(end)),
                app: app)
            queued[transfer.number] = transfer
        }
        return transfer
    }

    func ready(_ transfer: Transfer) {
        transfer.ready()
        update()
    }

    private func end(_ connection: Connection) -> TransferEnd {
        TransferEnd(server: app.servers.reference(to: connection.server), session: connection.session)
    }

    /// `baggage` are copies of files that are only there for this.
    @discardableResult
    func upload(
        _ files: [URL], to folder: RemotePath, on connection: Connection, baggage: [Staging] = []
    ) -> Transfer {
        let transfer = begin(.upload, connection: connection, place: folder.displayName)
        #if MAC_APP_STORE
        if transfer.isQueued {
            SandboxAccess.current?.remember(files, for: SandboxAccess.transfer(transfer.number, upload: true))
        }
        #endif
        baggage.forEach(transfer.keep)
        for file in files { transfer.upload(file, to: folder) }
        ready(transfer)
        return transfer
    }

    /// From `source` into `folder` on another server. To move things, the originals are deleted once
    /// everything has arrived.
    @discardableResult
    func copy(
        _ files: [(path: RemotePath, item: FileItem)], from source: Connection, to folder: RemotePath,
        on connection: Connection, isMove: Bool = false
    ) -> Transfer {
        let transfer = begin(
            isMove ? .move : .copy, from: source, connection: connection, place: folder.displayName)
        for (path, item) in files { transfer.copy(path, item, from: source, to: folder) }
        ready(transfer)
        return transfer
    }

    /// Into `folder` under the names they have on the server, unless those would be the same here.
    @discardableResult
    func download(
        _ files: [(path: RemotePath, item: FileItem)], from connection: Connection, to folder: URL,
        existing: Existing
    ) -> Transfer {
        let transfer = begin(.download, connection: connection, place: folder.lastPathComponent)
        #if MAC_APP_STORE
        if transfer.isQueued {
            SandboxAccess.current?.remember([folder], for: SandboxAccess.transfer(transfer.number, upload: false))
        }
        #endif
        let names = localNames(
            folder: folder.path, items: files.map { RemoteName(name: $0.item.rawName, isFolder: $0.item.isFolder) })
        for ((path, item), name) in zip(files, names) {
            transfer.download(path, item, to: folder.appending(path: name), existing: existing)
        }
        ready(transfer)
        return transfer
    }

    /// To a transfer that is going on already.
    @discardableResult
    func add(
        _ path: RemotePath, _ item: FileItem, to target: URL, existing: Existing, transfer: Transfer
    ) -> Transfer.Item {
        let added = transfer.download(path, item, to: target, existing: existing)
        ready(transfer)
        return added
    }

    @discardableResult
    func delete(_ files: [(path: RemotePath, item: FileItem)], on connection: Connection) -> Transfer {
        let transfer = begin(.delete, connection: connection, place: connection.server.title)
        for (path, item) in files { transfer.delete(path, item) }
        ready(transfer)
        return transfer
    }

    /// Goes on with only what the server did not permit before. `connection` is one that may. This takes
    /// the place of the first attempt, unless there is more to say about that.
    @discardableResult
    func redoDenied(of transfer: Transfer, on connection: Connection) -> Transfer? {
        // It may have been taken care of while the user was being asked.
        guard !transfer.denied.isEmpty, transfers.contains(where: { $0 === transfer }) else { return nil }
        let retry = begin(transfer.direction, connection: connection, place: transfer.place)
        // It has the files, and nothing is lost if the app is closed before this is over.
        if transfer.wasOnlyDenied { retry.original = transfer }
        retry.takeOverDenied(of: transfer)
        ready(retry)
        return retry
    }

    // MARK: Following

    /// Waits until everything from before is there.
    func loaded() async { await queue.loaded() }

    /// Temporary files that transfers still need. Nothing if there may be others, as the list cannot be read.
    func baggage() async -> [String]? { await queue.baggage() }

    private func find(_ number: UInt64) -> Transfer? {
        if queued[number] == nil { update() }
        return queued[number]
    }

    /// Something of a transfer has ended. If `isOver`, that was all of it.
    private func ended(_ item: Transfer.Item, of transfer: Transfer, isOver: Bool) {
        transfer.refresh()
        // Nobody looks at servers that are not open.
        for (connection, folder) in [(transfer.connection, item.changes), (transfer.source, item.empties)] {
            if let connection, let folder,
                !changed.contains(where: { $0.connection === connection && $0.folder == folder })
            {
                changed.append((connection, folder))
            }
        }
        if isOver {
            reportChanges()
            if let original = transfer.original, !transfer.canRetry {
                transfer.original = nil
                forget(original)
            }
            if !transfer.problems.isEmpty {
                NotificationCenter.default.post(name: Self.didFail, object: transfer)
            } else if transfer.isSettled, !transfer.wasCancelled {
                NotificationCenter.default.post(name: Self.didFinish, object: transfer)
            }
        }
        update()
        tidy()
    }

    /// Lets go of what is done, if the user wants that to happen by itself.
    private func tidy() {
        let old = sweeper.sweep(transfers.filter(\.isSettled), since: \.ended)
        guard !old.isEmpty else { return }
        old.forEach(forget)
        update()
    }

    /// So that windows showing these folders are up to date.
    private func reportChanges() {
        lastReport = .now
        let report = changed
        changed = []
        for (connection, folder) in report { connection.changed(folder) }
    }

    private func update() {
        guard !isStopping else { return }
        let groups = queue.transfers().map { ($0.id(), $0) }
        let known = Set(groups.map(\.0))
        #if MAC_APP_STORE
        for number in queued.keys where !known.contains(number) { SandboxAccess.current?.finish(number) }
        #endif
        queued = queued.filter { known.contains($0.key) }
        for (number, group) in groups where queued[number] == nil { queued[number] = Transfer(group, app: app) }
        let hidden = direct.compactMap(\.original).map(ObjectIdentifier.init)
        let all = (direct + groups.compactMap { queued[$0.0] }).filter { !hidden.contains(ObjectIdentifier($0)) }
        all.forEach { $0.refresh() }
        #if MAC_APP_STORE
        for transfer in queued.values where transfer.isSettled && !transfer.canRetry {
            SandboxAccess.current?.finish(transfer.number)
        }
        #endif
        let waiting = all.filter { !$0.isOver && !$0.isActive }
        let over = all.enumerated().filter(\.element.isOver).sorted { one, other in
            guard let ended = one.element.ended, let otherEnded = other.element.ended else { return one.offset < other.offset }
            // The core only knows the second, and puts them in order itself.
            return abs((ended - otherEnded) / .seconds(1)) < 1 ? one.offset < other.offset : ended > otherEnded
        }
        transfers = all.filter { !$0.isOver && $0.isActive } + waiting + over.map(\.element)
        heartbeat.isRunning = transfers.contains(where: \.isActive)
        NotificationCenter.default.post(name: Self.didChange, object: self)
    }

    private func tick() {
        active.forEach { $0.measure() }
        // Not after each of a thousand files.
        if !changed.isEmpty, .now - lastReport > .seconds(2) { reportChanges() }
        NotificationCenter.default.post(name: Self.didProgress, object: self)
    }

    // MARK: Control

    func retry(_ transfer: Transfer, isAutomatic: Bool = false) {
        transfer.retry(isAutomatic: isAutomatic)
        update()
    }

    func pauseAll() { queue.pauseAll() }
    func resumeAll() { queue.resumeAll() }
    var canPauseAny: Bool { transfers.contains(where: \.canPause) }
    var canResumeAny: Bool { transfers.contains(where: \.canResume) }

    /// Goes before everything else that has not begun yet.
    func prioritize(_ transfer: Transfer, _ isPrioritized: Bool) {
        queue.prioritize(transfer: transfer.number, isPrioritized: isPrioritized)
    }

    private var movable: [Transfer] { transfers.filter(\.canBeMoved) }

    /// Whether there is one to change places with.
    func canShift(_ transfer: Transfer, up isUp: Bool) -> Bool {
        let movable = movable
        guard let index = movable.firstIndex(where: { $0 === transfer }) else { return false }
        return isUp ? index > 0 : index + 1 < movable.count
    }

    /// Changes places with the one that is next to it.
    func shift(_ transfer: Transfer, up isUp: Bool) {
        let movable = movable
        guard canShift(transfer, up: isUp), let index = movable.firstIndex(where: { $0 === transfer }) else { return }
        let before = isUp ? index - 1 : index + 2
        queue.moveBefore(
            transfer: transfer.number, before: movable.indices.contains(before) ? movable[before].number : nil)
    }

    /// Takes a transfer off the list. If it is not over, this also stops it.
    func remove(_ transfer: Transfer) {
        transfer.cancel()
        forget(transfer)
        update()
    }

    private func forget(_ transfer: Transfer) {
        if let original = transfer.original { forget(original) }
        if transfer.isQueued {
            queue.remove(transfer: transfer.number)
        } else {
            direct.removeAll { $0 === transfer }
        }
    }

    /// What is paused, or could still be finished, stays.
    func clearFinished() {
        direct.filter(\.isClearable).forEach(forget)
        queue.clearFinished()
        update()
    }

    /// The server let us in, so what was waiting for that goes on.
    func connected(_ connection: Connection) { queue.connected(end: end(connection)) }

    /// What was going on waits until the user connects again, or until the app is started the next time.
    func disconnected(_ connection: Connection) {
        cancelDirect(on: connection)
        queue.disconnected(server: app.servers.reference(to: connection.server))
    }

    /// The device woke up or changed networks.
    func networkChanged() { queue.networkChanged() }

    /// How many would not go on after the app was closed.
    var endingWithApp: Int { direct.count(where: \.isActive) }

    /// Ends those that do not go on later.
    func cancelDirect(on connection: Connection? = nil) {
        for transfer in direct where connection.map(transfer.involves) ?? true { transfer.cancel() }
    }

    /// Closes an elevated connection once nothing uses it any more.
    func closeWhenUnused(_ elevated: Connection) {
        guard active.contains(where: { $0.involves(elevated) }) else { return elevated.close() }
        Task {
            while active.contains(where: { $0.involves(elevated) }) { try? await Task.sleep(for: .seconds(1)) }
            elevated.close()
        }
    }

    /// Stops everything because the app is about to end. What is in the queue goes on the next time. Not for use
    /// afterwards.
    func stop() async {
        guard !isStopping else { return }
        let isBusy = endingWithApp > 0
        cancelDirect()
        isStopping = true
        heartbeat.isRunning = false
        await queue.close(milliseconds: 3000)
        // Gives uploads as root a moment to remove their temporary files from the server.
        if isBusy { try? await Task.sleep(for: .seconds(1)) }
    }

    // MARK: What the core asks for

    @MainActor
    private final class Host: TransferHost {
        weak var center: TransferCenter?
        private nonisolated let isTold = OSAllocatedUnfairLock(initialState: false)

        func session(server: TransferServer) async -> TransferEnd? {
            center?.app.connections.end(for: server)
        }

        func resolve(transfer: UInt64, item: UInt32) async -> ConflictAnswer {
            guard let center, let transfer = center.find(transfer) else {
                return ConflictAnswer(resolution: .stop, forAll: false)
            }
            // It may have been waiting for the server until now.
            center.update()
            return await transfer.resolve(item, dialogs: center.app.dialogs)
        }

        nonisolated func ended(transfer: UInt64, item: UInt32, isOver: Bool) {
            Task { @MainActor in
                guard let center, let transfer = center.find(transfer),
                    let item = transfer.items(from: Int(item), most: 1).first
                else { return }
                center.ended(item, of: transfer, isOver: isOver)
            }
        }

        /// Comes rather often, and from any thread.
        nonisolated func changed() {
            let wasTold = isTold.withLock { isTold in
                defer { isTold = true }
                return isTold
            }
            guard !wasTold else { return }
            Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(30))
                isTold.withLock { $0 = false }
                center?.update()
            }
        }
    }
}
