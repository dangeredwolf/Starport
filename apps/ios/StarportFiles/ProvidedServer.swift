import FileProvider
import StarportCore

/// The server that a domain of the Files app stands for, and what is known about its files.
final class ProvidedServer {
    let mirror: Mirror
    let hasTopList: Bool
    private let manager: NSFileProviderManager?
    private let id: SavedServer.ID
    /// Reads what the app has written, which is why it is replaced when something does not work: the
    /// user may have entered a password since.
    private var connection: Connection?

    init(_ domain: NSFileProviderDomain) throws {
        manager = NSFileProviderManager(for: domain)
        guard let id = UUID(uuidString: domain.identifier.rawValue) else { throw CocoaError(.featureUnsupported) }
        self.id = id
        let app = Self.app()
        let known = ProvidedServers(folder: app.folder)
        guard let server = known[id] else { throw CocoaError(.fileNoSuchFile) }
        hasTopList = server.kind.hasTopList && server.folder.isEmpty
        // Not where the app could see it, as iOS ends extensions that keep a file open there.
        let folder = URL.applicationSupportDirectory.appending(path: "Mirrors")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        Self.removeOld(in: folder, except: Array(known.servers.keys))
        mirror = try Mirror(
            file: folder.appending(path: "\(id).sqlite").path, origin: Self.origin(of: server),
            start: server.kind.hasTopList && !server.folder.isEmpty && !server.folder.hasPrefix("/")
                ? "/" + server.folder : server.folder)
    }

    private static func app() -> AppContext { .standard(dialogs: SilentDialogs()) }

    /// What the files that are known came from. Whatever makes it another connection has to be here, as
    /// another key may log in as somebody else, and the region of S3 may lead elsewhere. Only what is
    /// there is added, so that mirrors of servers without either are kept.
    private static func origin(of server: SavedServer) -> String {
        var origin = "\(server.kind.rawValue)://\(server.user)@\(server.host):\(server.port ?? 0)"
        if let region = server.region, !region.isEmpty { origin += "\nregion=\(region)" }
        if server.kind == .sftp, let key = server.sshKey, !key.isEmpty { origin += "\nkey=\(key)" }
        // Private networks often use the same names for different servers.
        for jump in server.serverAddress.jumps {
            origin += "\nthrough=\(jump.server ?? "\(jump.user)@\(jump.host):\(jump.port ?? 0)")"
        }
        return origin
    }

    private static func removeOld(in folder: URL, except known: [SavedServer.ID]) {
        let names = Set(known.map(\.uuidString))
        let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        for file in files where !names.contains(String(file.lastPathComponent.prefix(36))) {
            try? FileManager.default.removeItem(at: file)
        }
    }

    // MARK: The connection

    func session() throws -> Session {
        if let connection { return connection.session }
        let app = Self.app()
        guard let server = ProvidedServers(folder: app.folder)[id] else { throw NSFileProviderError(.notAuthenticated) }
        let connection = try Connection(server: server, app: app)
        self.connection = connection
        return connection.session
    }

    /// Translates into what the system understands, and makes sure that the next try starts afresh if
    /// that could help.
    func explain(_ error: any Error) -> any Error {
        if error is NSFileProviderError || error is CocoaError { return error }
        if Task.isCancelled { return CocoaError(.userCancelled) }
        guard let error = error as? StarportError else { return Self.failure(error) }
        switch error.kind {
        case .notFound: return NSFileProviderError(.noSuchItem)
        case .notEmpty: return NSFileProviderError(.directoryNotEmpty)
        case .authenticationFailed, .untrusted, .cancelled:
            // Nobody can be asked here. The app will say when there is a reason to try again.
            close()
            return NSFileProviderError(.notAuthenticated)
        case .unreachable, .connectionLost, .timedOut: return NSFileProviderError(.serverUnreachable)
        case .permissionDenied:
            return CocoaError(.fileWriteNoPermission, userInfo: [NSLocalizedDescriptionKey: error.message])
        default: return Self.failure(error)
        }
    }

    private static func failure(_ error: any Error) -> any Error {
        NSFileProviderError(
            .cannotSynchronize,
            userInfo: [NSUnderlyingErrorKey: error, NSLocalizedDescriptionKey: error.localizedDescription])
    }

    func close() {
        connection?.close()
        connection = nil
    }

    // MARK: Items

    func provide(_ item: MirrorItem) -> ProvidedItem { ProvidedItem(item, hasTopList: hasTopList) }

    /// Whether the system is about to ask because this said so, and not the app.
    private var isAnnounced = false

    /// Something in the mirror has changed that the system did not do itself.
    func announce() {
        isAnnounced = true
        manager?.signalEnumerator(for: .workingSet) { error in
            if let error { NSLog("Cannot announce changes: %@", "\(error)") }
        }
    }

    /// For files on their way to the system. It wants them on the same disk.
    func temporaryFile() throws -> URL {
        let folder = try manager?.temporaryDirectoryURL() ?? FileManager.default.temporaryDirectory
        return folder.appending(path: UUID().uuidString)
    }

    @discardableResult
    func refresh(_ folder: Int64) async throws -> Bool {
        let session = try session()
        return try await cancellable {
            try await mirror.refresh(session: session, folder: folder, cancellation: $0)
        }
    }

    /// Looks again at the folders that the system has seen.
    func refreshKnown() async throws {
        let session = try session()
        // The app waits for a second before it tells, so whatever was looked at since is up to date. What
        // was found here does not call for more than what is due anyway.
        let pause: UInt32 = isAnnounced ? 10 : 1
        isAnnounced = false
        _ = try await cancellable {
            try await mirror.refreshKnown(session: session, unlessWithinSeconds: pause, limit: 50, cancellation: $0)
        }
    }

    func child(of folder: Int64, named name: String, isFolder: Bool? = nil) async throws -> MirrorItem? {
        try await refresh(folder)
        let matches = try mirror.children(folder: folder)?.filter { String(decoding: $0.name, as: UTF8.self) == name } ?? []
        if let isFolder, let exact = matches.first(where: { $0.isFolder == isFolder }) { return exact }
        return matches.first
    }
}
