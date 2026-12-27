import Foundation

/// The servers that the Files app may show, as they were when it got to know them. When an address
/// changes, what is still to be uploaded has to go to the old one.
nonisolated struct ProvidedServers {
    private(set) var servers: [UUID: SavedServer] = [:]
    private var file: StoredFile

    init(folder: URL) {
        file = StoredFile(folder.appending(path: "Files.json"))
        servers = file.load([UUID: SavedServer].self) ?? [:]
    }

    subscript(id: UUID) -> SavedServer? {
        get { servers[id] }
        set {
            guard servers[id] != newValue else { return }
            servers[id] = newValue
            do {
                try file.save(servers)
            } catch {
                NSLog("Cannot save %@: %@", file.url.path, "\(error)")
            }
        }
    }
}
