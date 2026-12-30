import Foundation
import StarportCore

/// Things copied or deleted by one action of the user, such as dropping five files. The core does it,
/// and this is what is known about it on the main thread.
final class Transfer: Identifiable {
    /// To copy and to move is from one server to another.
    typealias Direction = TransferDirection

    /// One of the things in it.
    struct Item {
        let number: UInt32
        let name: String
        let isFolder: Bool
        /// The folder on the server that this changes.
        let changes: RemotePath?
        /// The folder on the other server that this moves something out of.
        let empties: RemotePath?
        fileprivate let transfer: Transfer
    }

    let direction: Direction
    /// Where things are going to, or being deleted from, for display.
    let place: String
    /// How many things there are in it.
    private(set) var count = 0
    private var began = ContinuousClock.now
    /// When the last item ended. Nothing while there is more to do.
    private(set) var ended: ContinuousClock.Instant?
    /// What this goes on with, see `TransferCenter.redoDenied`.
    var original: Transfer?
    /// Called for each item that has ended, if this is not in the queue.
    var onItemEnd: (Item) -> Void = { _ in }
    /// How far along this was when it was last measured.
    private(set) var progress: TransferProgress

    /// Both ends, for what is not in the queue.
    private let direct: (connection: Connection, source: Connection?)?
    private weak var app: AppContext?
    private let server: TransferServer?
    private let sourceServer: TransferServer?
    private let group: TransferGroup
    private var details: TransferDetails
    private var summary: TransferSummary
    private var baggage: [Staging] = []

    /// One that ends with the app, see `TransferCenter`.
    init(_ direction: Direction, from source: Connection? = nil, connection: Connection, place: String) {
        self.direction = direction
        self.place = place
        direct = (connection, source)
        (server, sourceServer) = (nil, nil)
        let conflicts = Conflicts()
        group = TransferGroup(session: connection.session, conflicts: conflicts)
        progress = group.progress()
        summary = group.summary()
        details = group.details()
        conflicts.transfer = self
    }

    /// One of those in the queue.
    init(_ group: TransferGroup, app: AppContext) {
        self.group = group
        self.app = app
        direct = nil
        direction = group.direction() ?? .copy
        place = group.place()
        (server, sourceServer) = (group.server(), group.source())
        progress = group.progress()
        summary = group.summary()
        details = group.details()
        count = Int(group.count())
    }

    /// Whether it goes on after the app was closed.
    var isQueued: Bool { direct == nil }
    /// Stays the same after starting the app again, if it is in the queue.
    var number: UInt64 { group.id() }

    /// Where things are going to, or else where they come from. Nothing if that is not open.
    var connection: Connection? { direct?.connection ?? server.flatMap { app?.connections.connection(to: $0) } }
    /// The other server, if things come from one, and if that is open.
    var source: Connection? {
        if let direct { return direct.source }
        return sourceServer.flatMap { app?.connections.connection(to: $0) }
    }

    var serverTitle: String { direct?.connection.server.title ?? title(of: server) ?? "" }
    var sourceTitle: String? { direct.map { $0.source?.server.title } ?? title(of: sourceServer) }
    /// Whether the server is still saved, whatever its address is.
    var isServerKnown: Bool { server.map { app?.servers.server(for: $0) != nil } ?? true }

    private func title(of server: TransferServer?) -> String? {
        server.map { app?.servers.server(for: $0)?.title ?? $0.name }
    }

    // MARK: Items

    /// There can be thousands, so only ask for what is of interest.
    func items(from first: Int, most: Int) -> [Item] {
        let items = group.items(skip: UInt32(clamping: first), most: UInt32(clamping: most))
        return items.enumerated().map { index, item in
            Item(
                number: UInt32(clamping: first + index), name: item.name, isFolder: item.isFolder, changes: item.changes,
                empties: direction == .move ? item.removes?.parent() : nil, transfer: self)
        }
    }

    var items: [Item] { items(from: 0, most: .max) }

    fileprivate func state(of number: UInt32) -> (state: TransferState, totals: Totals)? {
        group.items(skip: number, most: 1).first.map { ($0.state, $0.totals) }
    }

    /// What is going on in a folder. Of the files that are done, only some.
    func files(of item: Item, most: Int) async -> TransferFiles? {
        await group.files(item: item.number, skip: 0, most: UInt32(clamping: most))
    }

    fileprivate func end(of number: UInt32) async {
        _ = await group.end(item: number)
        refresh()
    }

    @discardableResult
    func upload(_ file: URL, to folder: RemotePath, existing: Existing = .fail) -> Item {
        let isFolder = (try? file.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
        let name = file.lastPathComponent
        return added(
            group.addUpload(name: name, isFolder: isFolder, local: file.path, folder: folder, existing: existing))
    }

    @discardableResult
    func download(_ path: RemotePath, _ item: FileItem, to target: URL, existing: Existing) -> Item {
        added(
            group.addDownload(name: item.name, remote: path, kind: item.kind, local: target.path, existing: existing))
    }

    /// From the other server. To move something, the original is deleted once everything has arrived.
    @discardableResult
    func copy(
        _ path: RemotePath, _ item: FileItem, from source: Connection, to folder: RemotePath, existing: Existing = .fail
    ) -> Item {
        added(
            group.addCopy(
                name: item.name, from: source.session, path: path, kind: item.kind, folder: folder, existing: existing,
                isMove: direction == .move))
    }

    @discardableResult
    func delete(_ path: RemotePath, _ item: FileItem) -> Item {
        added(group.addDelete(name: item.name, path: path, kind: item.kind))
    }

    /// Goes on with what the server did not permit another transfer, over the connection of this one.
    func takeOverDenied(of other: Transfer) {
        for number in other.summary.denied {
            if let number = group.takeOver(other: other.group, item: number) { added(number) }
        }
    }

    /// Files that are only there for this. They stay for as long as there may be another try, even if the app
    /// is closed in between.
    func keep(_ staging: Staging) {
        guard isQueued else { return baggage.append(staging) }
        group.addBaggage(path: staging.folder.path)
        staging.handOver()
    }

    @discardableResult
    private func added(_ number: UInt32) -> Item {
        count = Int(group.count())
        if !isQueued { follow(number) }
        return items(from: Int(number), most: 1)[0]
    }

    /// The queue says by itself when something has ended.
    private func follow(_ number: UInt32) {
        Task {
            await end(of: number)
            if !isActive, !canRetry { baggage = [] }
            onItemEnd(items(from: Int(number), most: 1)[0])
        }
    }

    /// Nothing in the queue begins before this.
    func ready() {
        group.ready()
        refresh()
    }

    // MARK: State

    /// Finds out what has changed.
    func refresh() {
        details = group.details()
        summary = group.summary()
        count = Int(group.count())
        measure()
        if isActive || !isOver {
            ended = nil
        } else if ended == nil {
            // It may have been over before the app was started.
            let age = details.ended.map { Date.now.timeIntervalSince1970 - Double($0) } ?? 0
            ended = .now - .seconds(max(0, isQueued ? age : 0))
        }
    }

    var phase: TransferPhase { details.phase }
    /// What the user has to do, if it waits for them.
    var need: TransferNeed? { details.need }
    /// Why it does not go on right now.
    var trouble: String? { details.trouble }
    var triesAgain: Bool { details.retriesInSeconds != nil }
    /// Whether it goes on without the user, or is about to ask them something.
    var isActive: Bool { details.isActive }
    /// Whether nothing is going to happen any more, unless the user wants it to.
    var isOver: Bool { details.isOver }
    /// Whether it does not go on without the user, although it could.
    var needsUser: Bool { phase == .waitingForUser && need != .conflict }
    /// Whether the user should have a look.
    var needsAttention: Bool { needsUser || isOver && !problems.isEmpty }
    /// Whether it is over, with nothing left to say or do about it.
    var isSettled: Bool { isOver && summary.isSettled }
    /// Whether clearing the list takes it off.
    /// Whether it uses this connection, or one that is the same in sudo mode.
    func involves(_ other: Connection) -> Bool {
        [connection, source].contains { $0 === other || ($0?.ordinary).map { $0 === other } ?? false }
    }
    var isClearable: Bool { isQueued ? details.isClearable : !isActive }
    var time: Duration { (ended ?? .now) - began }
    /// Everything that did not work out, in sentences.
    var problems: [String] { summary.problems }
    /// Whether there is nothing to show for it at all.
    var hasFailed: Bool { summary.hasFailed }
    var wasCancelled: Bool { summary.wasCancelled }
    /// By the system, and not by the user.
    var wasPaused: Bool { summary.wasInterrupted }
    var canRetry: Bool { isOver && summary.canRetry }
    /// Whether this is safe to pick up again without asking.
    var isSafeToRetry: Bool { !isActive && summary.canResume }
    var canPause: Bool { isQueued && details.canPause }
    var canResume: Bool { isQueued && details.canResume }
    /// Whether the user can change when it begins.
    var canBeMoved: Bool { isQueued && !isOver && phase != .preparing && phase != .transferring }
    var isPrioritized: Bool { details.isPrioritized }
    var skipped: Int { Int(summary.skipped) }
    /// What the server did not permit, once everything is over.
    var denied: [Item] { isActive ? [] : summary.denied.flatMap { items(from: Int($0), most: 1) } }
    /// Whether that is all that went wrong.
    var wasOnlyDenied: Bool { summary.wasOnlyDenied }
    var savedFiles: [URL] { summary.savedFiles.map { URL(filePath: $0) } }

    /// Call regularly while this is active.
    func measure() {
        progress = group.progress()
    }

    // MARK: Control

    func cancel() {
        group.cancel()
    }

    /// Leaves out one of the things in it.
    func cancel(_ item: Item) {
        group.cancelItem(item: item.number)
    }

    /// Stays like this until the user wants it to go on, even if the app is started again.
    func pause() {
        group.pause()
    }

    /// Stops because the system wants it to. It can go on later.
    func suspend() {
        group.suspend()
    }

    /// Picks up where it ended, or goes on with what is paused or waiting. If nobody has asked for it, this only
    /// does what is safe.
    func retry(isAutomatic: Bool = false) {
        if !isActive { (began, ended) = (.now, nil) }
        for number in group.retry(isAutomatic: isAutomatic) where !isQueued { follow(number) }
        refresh()
    }

    /// Asks what to do with something whose name is taken.
    func resolve(_ number: UInt32, dialogs: any Dialogs) async -> ConflictAnswer {
        guard !Task.isCancelled else { return ConflictAnswer(resolution: .stop, forAll: false) }
        // The user may have settled that once and for all.
        if let answer = Preferences.conflictAnswer { return answer }
        return await dialogs.conflict(over: items(from: Int(number), most: 1)[0], of: self)
    }
}

@MainActor
private final class Conflicts: ConflictPrompter {
    weak var transfer: Transfer?

    func resolve(item: UInt32) async -> ConflictAnswer {
        guard let transfer, let dialogs = transfer.connection?.dialogs else {
            return ConflictAnswer(resolution: .stop, forAll: false)
        }
        return await transfer.resolve(item, dialogs: dialogs)
    }
}

extension TransferProgress {
    /// From 0 to 1, or nothing if there is no telling yet.
    nonisolated var fraction: Double? { permille.map { Double($0) / 1000 } }
}

extension Totals {
    /// For something that goes on by itself, and without its speed.
    nonisolated var progress: TransferProgress { overallProgress(all: [self]) }
}

extension Transfer.Item {
    /// As it is right now.
    var state: TransferState { transfer.state(of: number)?.state ?? .cancelled }
    var totals: Totals? { transfer.state(of: number)?.totals }

    /// Waits for it to be over, one way or another.
    func end() async {
        await transfer.end(of: number)
    }

    /// Why there is nothing to show for it, or why a folder transfer is incomplete.
    var error: (any Error)? {
        switch state {
        case .waiting, .running:
            nil
        case .done(_, let problems):
            problems.first.map { first in
                StarportError.Failed(
                    kind: first.kind, message: Words.problems(first.message, count: problems.count))
            }
        case .skipped, .cancelled, .interrupted:
            CocoaError(.userCancelled)
        case .failed(let kind, let message):
            StarportError.Failed(kind: kind, message: message)
        }
    }
}
