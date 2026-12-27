import Foundation
import StarportCore

/// A server in use, shared by every window that shows it. Stays until the user disconnects.
final class Connection {
    static let didChangeState = Notification.Name("ConnectionDidChangeState")
    /// Something in `folderKey` changed, by our own doing.
    static let didChangeFolder = Notification.Name("ConnectionDidChangeFolder")
    static let folderKey = "folder"
    /// What was at `folderKey` is now at `targetKey`, by our own doing.
    static let didMove = Notification.Name("ConnectionDidMove")
    static let targetKey = "target"
    /// On S3, a file and a folder may have the same name, and only one of them was moved.
    static let isFolderKey = "isFolder"
    /// Set if it was done by means of Finder.
    static let byDriveKey = "byDrive"

    /// Its name and the folder where it opens may change while it is in use.
    private(set) var server: SavedServer
    /// Only a browser can own a sudo session. It is never registered with Connections.
    private(set) var ordinary: Connection?
    private(set) var isClosed = false
    /// Nothing if it is only there for transfers. Then nobody gets to see it.
    fileprivate weak var owner: Connections?
    let session: Session
    let dialogs: any Dialogs

    /// What was made of the latest listing of each folder. The core knows which ones are still good.
    private var known: [RemotePath: (revision: UInt64, items: [FileItem])] = [:]

    init(server: SavedServer, app: AppContext) throws {
        self.server = server
        dialogs = app.dialogs
        let questions = Questions(
            server: server, secrets: app.secrets, certificates: app.certificates, dialogs: app.dialogs)
        session = try Session(
            address: server.serverAddress, known: app.servers.known, ssh: app.ssh, prompter: questions)
        questions.connection = self
    }

    private init(ordinary: Connection, session: Session) {
        self.ordinary = ordinary
        server = ordinary.server
        dialogs = ordinary.dialogs
        self.session = session
    }

    var canElevate: Bool { !isClosed && ordinary == nil && server.kind == .sftp }
    /// There is no reason to suggest sudo before the server has refused something.
    var offersSudo: Bool { canElevate && session.wasDenied() }

    func prepareSudo() async throws -> SudoPrompt {
        guard canElevate else { throw CancellationError() }
        return try await cancellable { try await session.prepareSudo(cancellation: $0) }
    }

    /// Called only by the affirmative button of the sudo dialog.
    func elevated(_ prompt: SudoPrompt, password: String, remember: Bool) async throws -> Connection {
        guard canElevate else { throw CancellationError() }
        let elevated = try await cancellable {
            try await prompt.confirm(password: password, remember: remember, cancellation: $0)
        }
        guard !isClosed, !Task.isCancelled else {
            elevated.disconnect()
            throw CancellationError()
        }
        return Connection(ordinary: self, session: elevated)
    }

    /// Whether the server has answered yet. The core reconnects by itself, so this is not about
    /// any particular connection.
    var isEstablished: Bool { session.isEstablished() }

    /// The server let us in, for the first time.
    func established() {
        guard let owner else { return }
        owner.established(self)
        NotificationCenter.default.post(name: Self.didChangeState, object: self)
    }

    /// Takes on what makes no difference to the connection.
    fileprivate func update(_ server: SavedServer) {
        guard server != self.server, server.isSameConnection(as: self.server) else { return }
        self.server = server
        NotificationCenter.default.post(name: Self.didChangeState, object: self)
    }

    // MARK: Folders

    func startFolder(for server: SavedServer? = nil) async throws -> RemotePath {
        try await session.startFolder((server ?? self.server).folder)
    }

    /// Whether this is the list of buckets or shares. They are managed elsewhere, and there are no files
    /// next to them, so nothing can be changed there.
    func isTopList(_ folder: RemotePath) -> Bool {
        server.kind.hasTopList && folder == .root
    }

    func lastKnownContents(of folder: RemotePath) -> [FileItem]? {
        guard let listing = session.known(folder: folder) else {
            known[folder] = nil
            return nil
        }
        let revision = listing.revision()
        if let known = known[folder], known.revision == revision { return known.items }
        let items = listing.entries().map(FileItem.init)
        known[folder] = (revision, items)
        return items
    }

    /// Asks the server. Anybody else already waiting for the same folder shares the answer, unless
    /// it has to be `fresh` because something was just changed.
    ///
    /// If the caller is cancelled, the listing may still finish on its own, as stopping it would
    /// cost a connection.
    func contents(of folder: RemotePath, fresh: Bool = false) async throws -> [FileItem] {
        let listing = try await session.contents(of: folder, fresh: fresh)
        let revision = listing.revision()
        if let known = known[folder], known.revision == revision { return known.items }
        let items = await Self.items(in: listing)
        if known[folder].map({ $0.revision < revision }) ?? true { known[folder] = (revision, items) }
        return items
    }

    @concurrent
    nonisolated private static func items(in listing: Listing) async -> [FileItem] {
        listing.entries().map(FileItem.init)
    }

    /// If both lead to the same server, the one to use for what is between them, such as moving something
    /// from one tab to another. Only one of them may be elevated.
    func inCommon(with other: Connection?) -> Connection? {
        guard let other, (ordinary ?? self) === (other.ordinary ?? other) else { return nil }
        return ordinary != nil ? self : other
    }

    /// For the folder of a vault that is open.
    func lockVault(_ folder: RemotePath) {
        ordinary?.lockVault(folder)
        session.lockVault(folder: folder)
        // Nobody should find in here what they need a password for elsewhere.
        known = known.filter { !$0.key.isInside(folder: folder) }
    }

    /// Call after changing what is in `folder`.
    func changed(_ folder: RemotePath) {
        ordinary?.changed(folder)
        session.changed(folder: folder)
        NotificationCenter.default.post(
            name: Self.didChangeFolder, object: self, userInfo: [Self.folderKey: folder])
    }

    /// Call after `path` was deleted.
    func gone(_ path: RemotePath) {
        ordinary?.gone(path)
        session.gone(path: path)
    }

    /// Call after renaming or moving something.
    func moved(_ old: RemotePath, to new: RemotePath, isFolder: Bool) {
        gone(old)
        NotificationCenter.default.post(
            name: Self.didMove, object: self,
            userInfo: [Self.folderKey: old, Self.targetKey: new, Self.isFolderKey: isFolder])
    }

    // The same for what was done in Finder. The core knows about it already.

    func changedByDrive(_ folder: RemotePath) {
        NotificationCenter.default.post(
            name: Self.didChangeFolder, object: self, userInfo: [Self.folderKey: folder, Self.byDriveKey: true])
    }

    func movedByDrive(_ old: RemotePath, to new: RemotePath, isFolder: Bool) {
        NotificationCenter.default.post(
            name: Self.didMove, object: self,
            userInfo: [
                Self.folderKey: old, Self.targetKey: new, Self.isFolderKey: isFolder, Self.byDriveKey: true,
            ])
    }

    /// Ends what is going on. Not for use afterwards. Finished transfers still refer to this, so it would
    /// not go away by itself.
    func close() {
        guard !isClosed else { return }
        isClosed = true
        session.disconnect()
    }
}

final class Connections {
    static let didChange = Notification.Name("ConnectionsDidChange")

    private(set) var all: [Connection] = []
    private unowned let app: AppContext

    private let observers = Observers()

    init(app: AppContext) {
        self.app = app
        observers.observe(ServerList.didChange) { [weak self] notification in
            guard let self, notification.object as? ServerList === self.app.servers else { return }
            for server in self.app.servers.servers { self[server.id]?.update(server) }
        }
        observers.observe(Connection.didMove) { [weak self] notification in
            guard let self, let connection = notification.object as? Connection,
                all.contains(where: { $0 === connection.ordinary ?? connection }),
                let old = notification.userInfo?[Connection.folderKey] as? RemotePath,
                let new = notification.userInfo?[Connection.targetKey] as? RemotePath,
                let isFolder = notification.userInfo?[Connection.isFolderKey] as? Bool
            else { return }
            self.app.servers.moved(old, to: new, isFolder: isFolder, on: connection.server)
        }
    }

    subscript(id: SavedServer.ID) -> Connection? {
        all.first { $0.server.id == id }
    }

    /// The connection to `server`, which is not contacted until it is asked for something.
    func open(_ server: SavedServer) throws -> Connection {
        if let existing = self[server.id] {
            // Where it starts is no reason to stop what is going on.
            if leads(existing, to: server) { return existing }
            close(existing)
        }
        let connection = try Connection(server: server, app: app)
        connection.owner = self
        all.append(connection)
        NotificationCenter.default.post(name: Self.didChange, object: self)
        return connection
    }

    /// Not if a server on the way there was changed.
    private func leads(_ connection: Connection, to server: SavedServer) -> Bool {
        connection.server.isSameConnection(as: server)
            && connection.session.leadsTo(address: server.serverAddress, known: app.servers.known)
    }

    fileprivate func established(_ connection: Connection) { app.transfers.connected(connection) }

    /// The one to a server that a transfer is about, if it is open.
    func connection(to server: TransferServer) -> Connection? {
        UUID(uuidString: server.id).flatMap { self[$0] }
            ?? all.first { $0.server.serverAddress.isSameConnection(other: server.address) }
    }

    /// How to get to a server that something is still to be sent to, or to be fetched from. If the user has not
    /// opened it, it does not show up anywhere. Nothing if the server is not saved any more.
    func end(for server: TransferServer) -> TransferEnd? {
        guard let saved = app.servers.server(for: server) else { return nil }
        let open = self[saved.id] ?? connection(to: server)
        guard let connection = try? open ?? Connection(server: saved, app: app) else { return nil }
        return TransferEnd(
            server: app.servers.reference(to: connection.server), session: connection.session,
            isOnlyForTransfers: open == nil)
    }

    /// The connection for something that was opened before, however long ago. Makes one if the user has
    /// disconnected, as saving a file is asking for it to be on the server.
    func reopen(_ server: SavedServer) throws -> Connection {
        if let open = all.first(where: { leads($0, to: server) }) { return open }
        if let listed = app.servers.servers.first(where: { $0.isSameConnection(as: server) }) {
            return try open(listed)
        }
        var server = server
        // The address in the list was changed. This is still for the old one.
        if app.servers[server.id] != nil || self[server.id] != nil { server.id = UUID() }
        return try open(server)
    }

    func close(_ connection: Connection) {
        guard all.contains(where: { $0 === connection }) else { return }
        all.removeAll { $0 === connection }
        app.transfers.disconnected(connection)
        connection.close()
        NotificationCenter.default.post(name: Self.didChange, object: self, userInfo: ["closed": connection])
    }

    func networkChanged() {
        all.forEach { $0.session.networkChanged() }
        app.transfers.networkChanged()
    }
}
