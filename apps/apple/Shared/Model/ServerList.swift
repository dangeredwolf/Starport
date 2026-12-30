import Foundation
import StarportCore

/// The servers that the user has saved, and the folders that are pinned below them.
final class ServerList {
    /// Either of them.
    static let didChange = Notification.Name("ServerListDidChange")

    private(set) var servers: [SavedServer] = []
    private var file: StoredFile
    private let pins: PinStore
    /// Those that the user has removed here since the app was started, and not on another device.
    private(set) var removedHere: Set<SavedServer.ID> = []

    init(folder: URL) {
        file = StoredFile(folder.appending(path: "Servers.json"))
        pins = PinStore(folder: folder.path)
        servers = file.load([SavedServer].self) ?? []
    }

    subscript(id: SavedServer.ID) -> SavedServer? {
        servers.first { $0.id == id }
    }

    /// For whatever may lead through some of them.
    var known: [KnownServer] {
        servers.map {
            KnownServer(
                id: $0.id.uuidString, title: $0.title, address: $0.serverAddress, requiresPresence: $0.isGuarded)
        }
    }

    /// What to choose from for the way to `server`.
    func jumpChoices(for server: SavedServer) -> JumpChoices {
        JumpChoices(
            id: server.id.uuidString, through: server.serverAddress.jumps, known: known, isOptional: true)
    }

    /// What the user calls the servers on the way to `server`, up to that one. `nil` if there are none.
    func route(to server: SavedServer) -> String? {
        let address = server.serverAddress
        guard !address.jumps.isEmpty, !server.host.isEmpty, let route = try? address.route(known: known) else {
            return nil
        }
        return (route + [server.title]).joined(separator: " → ")
    }

    /// The server of a transfer as it is now, which may have another address. Nothing if it was removed since.
    func server(for server: TransferServer) -> SavedServer? {
        guard let id = UUID(uuidString: server.id) else { return SavedServer(server) }
        return self[id]
    }

    /// What transfers remember a server by. Those that are not saved have no identity.
    func reference(to server: SavedServer) -> TransferServer {
        TransferServer(
            id: self[server.id] == nil ? "" : server.id.uuidString, name: server.title, address: server.serverAddress)
    }

    /// Where an address leads, such as `sftp://example.com/var/www`. Takes the rest from a saved
    /// server, if one goes by that address.
    func server(for url: URL) -> SavedServer? {
        guard var server = SavedServer(url: url) else { return nil }
        // Without a user, an address says nothing about who to log in as.
        let address = server.serverAddress
        let known = servers.first { address.means(saved: $0.serverAddress) }
        if let known {
            server.id = known.id
            server.name = known.name
            server.user = known.user
            server.region = known.region
            server.sshKey = known.sshKey
            server.through = known.through
            server.icon = known.icon
            server.iconColor = known.iconColor
            server.isGuarded = known.isGuarded
        }
        return server
    }

    /// Adds the server, or updates the one with the same identity.
    func save(_ server: SavedServer) throws {
        var updated = servers
        if let index = updated.firstIndex(where: { $0.id == server.id }) {
            updated[index] = server
        } else {
            updated.append(server)
        }
        try write(updated)
    }

    /// All of them, or none if that fails.
    func add(_ added: [SavedServer]) throws {
        try write(servers + added)
    }

    func remove(_ id: SavedServer.ID) throws {
        // If this fails, the server stays, and so do its pins.
        try store(servers.filter { $0.id != id })
        removedHere.insert(id)
        changed()
        _ = pins.forget(server: id.uuidString)
    }

    /// What another device has made of the list. `folders` has all pins of those servers that may have others now.
    /// If this fails, some of it may be in effect nevertheless, but gone the next time that the app is started.
    func replace(_ updated: [SavedServer], pins folders: [SavedServer.ID: [RemotePath]]) throws {
        let removed = Set(servers.map(\.id)).subtracting(updated.map(\.id))
        try store(updated)
        for id in removed { _ = pins.forget(server: id.uuidString) }
        for (id, wanted) in folders {
            for folder in pinned(on: id) where !wanted.contains(folder) {
                _ = pins.unpin(server: id.uuidString, path: folder)
            }
            for folder in wanted { _ = pins.pin(server: id.uuidString, path: folder) }
        }
        changed()
        guard pins.save() else { throw CocoaError(.fileWriteUnknown) }
    }

    /// To the place that another server has now.
    func move(_ id: SavedServer.ID, to index: Int) throws {
        guard let server = self[id] else { return }
        var updated = servers.filter { $0.id != id }
        updated.insert(server, at: min(max(index, 0), updated.count))
        if updated != servers { try write(updated) }
    }

    // MARK: Pinned folders

    func pinned(on id: SavedServer.ID) -> [RemotePath] { pins.folders(server: id.uuidString) }

    func isPinned(_ folder: RemotePath, on id: SavedServer.ID) -> Bool {
        pins.contains(server: id.uuidString, path: folder)
    }

    /// Also saves the server if it was only in use for now, or there would be nothing to pin them to.
    func pin(_ folders: [RemotePath], on server: SavedServer) throws {
        if self[server.id] == nil { try save(server) }
        for folder in folders { _ = pins.pin(server: server.id.uuidString, path: folder) }
        changed()
    }

    func unpin(_ folders: [RemotePath], on id: SavedServer.ID) {
        for folder in folders { _ = pins.unpin(server: id.uuidString, path: folder) }
        changed()
    }

    /// Something was moved on `server`, which may be in the list under several names.
    func moved(_ old: RemotePath, to new: RemotePath, isFolder: Bool, on server: SavedServer) {
        // On S3, there may be a folder with the same name as a file, which stays where it is.
        guard isFolder || !server.kind.isS3 else { return }
        let ids = servers.filter { $0.isSameConnection(as: server) }.map(\.id.uuidString)
        // Not `contains`, which would stop at the first.
        let changes = ids.filter { pins.moved(server: $0, old: old, new: new) }
        if !changes.isEmpty { changed() }
    }

    private func write(_ updated: [SavedServer]) throws {
        try store(updated)
        changed()
    }

    private func store(_ updated: [SavedServer]) throws {
        try file.save(updated, formatting: [.prettyPrinted, .sortedKeys])
        servers = updated
        removedHere.subtract(updated.map(\.id))
        #if MAC_APP_STORE
        let keys = updated.compactMap(\.sshKey) + updated.flatMap { $0.through?.compactMap(\.sshKey) ?? [] }
        SandboxAccess.current?.retainKeys(Set(keys))
        #endif
    }

    private func changed() {
        NotificationCenter.default.post(name: Self.didChange, object: self)
    }
}
