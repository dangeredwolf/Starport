import AppIntents
import StarportCore

/// Does the work of the shortcuts.
///
/// They may run while nobody is looking, so nothing is asked. What the user did in the app before has
/// to be enough: a password that was remembered, or a server that is in use right now.
final class ShortcutSupport {
    let app: AppContext
    /// Whether the user has the app in front of them, or could.
    private let isInUse: () -> Bool
    private let show: (SavedServer, RemotePath?) async -> Void

    init(
        app: AppContext, isInUse: @escaping () -> Bool = { true },
        show: @escaping (SavedServer, RemotePath?) async -> Void
    ) {
        self.app = app
        self.isInUse = isInUse
        self.show = show
    }

    /// Call when the app is started, as shortcuts may be the reason for that.
    func register() {
        AppDependencyManager.shared.add(dependency: self)
        StarportShortcuts.updateAppShortcutParameters()
        observers.observe(ServerList.didChange, from: app.servers) { _ in
            StarportShortcuts.updateAppShortcutParameters()
        }
    }

    private let observers = Observers()

    // MARK: Connections

    /// Kept for a moment, as shortcuts tend to do one thing after another.
    private var quiet: AppContext?
    private var running = 0
    private var lastUse = ContinuousClock.now
    private static let patience = Duration.seconds(60)

    private func connection(to server: SavedServer) throws -> Connection {
        if isInUse(), let open = app.connections[server.id], open.isEstablished,
            open.server.isSameConnection(as: server)
        {
            return open
        }
        if running == 0, .now - lastUse > Self.patience { forget() }
        let context = quiet ?? app.quiet()
        quiet = context
        return try context.connections.open(server)
    }

    /// Next time, everything is read again. The user may have entered a password since.
    private func forget() {
        guard let old = quiet else { return }
        quiet = nil
        old.connections.all.forEach(old.connections.close)
    }

    private func with<T>(
        _ id: SavedServer.ID, _ work: (Connection, SavedServer) async throws -> T
    ) async throws -> T {
        guard let server = app.servers[id] else { throw ShortcutError.unknownServer }
        let connection = try connection(to: server)
        running += 1
        defer {
            running -= 1
            lastUse = .now
            Task {
                try? await Task.sleep(for: Self.patience)
                if running == 0, .now - lastUse >= Self.patience { forget() }
            }
        }
        do {
            return try await work(connection, server)
        } catch let error as StarportError {
            if error.isCancellation, Task.isCancelled { throw CancellationError() }
            switch error.kind {
            case .authenticationFailed, .untrusted, .cancelled:
                // Others may still be busy with it.
                if running == 1 { forget() }
                throw ShortcutError.needsUser(server.title, error.message)
            default:
                throw ShortcutError.failed(error.message)
            }
        }
    }

    /// `path` is as somebody would type it. What does not start at the top is in the folder where the
    /// server opens.
    func resolve(
        _ path: String?, on connection: Connection, for server: SavedServer? = nil
    ) async throws -> RemotePath {
        let server = server ?? connection.server
        let path = path?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        var names = path.split(separator: "/").filter { $0 != "." }
        var folder: RemotePath
        if path.hasPrefix("/") || (server.kind.hasTopList && !path.isEmpty && server.folder.isEmpty) {
            folder = .root
        } else if names.first == "~" {
            names.removeFirst()
            folder = try await connection.session.home()
        } else {
            folder = try await connection.startFolder(for: server)
        }
        for name in names { folder = name == ".." ? folder.parent() : folder.child(name: Data(name.utf8)) }
        return folder
    }

    /// Shows what is new to whoever is looking at that folder.
    private func changed(_ folder: RemotePath, on connection: Connection) {
        connection.changed(folder)
        if let other = app.connections[connection.server.id], other !== connection { other.changed(folder) }
    }

    // MARK: What shortcuts can do

    func open(_ id: SavedServer.ID, folder: String?) async throws {
        guard let server = app.servers[id] else { throw ShortcutError.unknownServer }
        guard let folder, !folder.isEmpty else { return await show(server, nil) }
        // The user is there, so this one may ask.
        let connection = try app.connections.open(server)
        await show(server, try await resolve(folder, on: connection, for: server))
    }

    func list(_ id: SavedServer.ID, folder: String?, hidden: Bool) async throws -> [(path: RemotePath, item: FileItem)] {
        try await with(id) { connection, server in
            let folder = try await resolve(folder, on: connection, for: server)
            let items = try await connection.contents(of: folder).filter { hidden || !$0.isHidden }
            return await FileOrder().sort(items).map { (folder.child(name: $0.rawName), $0) }
        }
    }

    /// Tells where the files are now.
    func upload(
        _ files: [URL], to folder: String?, on id: SavedServer.ID, existing: Existing,
        progress: @escaping (Totals) -> Void = { _ in }
    ) async throws -> [RemotePath] {
        try await with(id) { connection, server in
            let folder = try await resolve(folder, on: connection, for: server)
            let jobs = files.map { connection.session.upload(local: $0.path, folder: folder, existing: existing) }
            defer { changed(folder, on: connection) }
            return try await run(jobs, progress).compactMap(\.remote)
        }
    }

    func download(
        _ path: String, from id: SavedServer.ID, progress: @escaping (Totals) -> Void = { _ in }
    ) async throws -> URL {
        try await with(id) { connection, server in
            let path = try await resolve(path, on: connection, for: server)
            guard let name = path.name().map({ String(decoding: $0, as: UTF8.self) }),
                try await !connection.session.isFolder(path)
            else { throw ShortcutError.isFolder(path.displayName) }
            // The shortcut goes on with it after this has ended.
            let target = try Staging(lasting: true).folder.appending(path: name)
            let job = connection.session.download(
                remote: path, kind: .file, local: target.path, existing: .replace)
            guard let file = try await run([job], progress).first?.local else { throw CocoaError(.fileReadUnknown) }
            return URL(filePath: file)
        }
    }

    func makeFolder(_ path: String, on id: SavedServer.ID) async throws -> RemotePath {
        try await with(id) { connection, server in
            let path = try await resolve(path, on: connection, for: server)
            do {
                try await connection.session.makeFolder(path)
            } catch let error as StarportError where error.kind == .alreadyExists {
                // Shortcuts that run every day should not fail from the second day on.
                guard try await connection.session.isFolder(path) else { throw error }
            }
            changed(path.parent(), on: connection)
            return path
        }
    }

    /// All at once. The core knows how much the server can take.
    private func run(_ jobs: [Job], _ progress: @escaping (Totals) -> Void) async throws -> [Outcome] {
        let report = { progress(overallProgress(all: jobs.map { $0.totals() }).totals) }
        let reporting = Task {
            while !Task.isCancelled {
                report()
                try await Task.sleep(for: .milliseconds(500))
            }
        }
        defer { reporting.cancel() }
        let outcomes = try await withThrowingTaskGroup(of: (Int, Outcome).self) { group in
            for (index, job) in jobs.enumerated() { group.addTask { (index, try await job.run()) } }
            var outcomes: [(Int, Outcome)] = []
            for try await outcome in group { outcomes.append(outcome) }
            return outcomes.sorted { $0.0 < $1.0 }.map(\.1)
        }
        report()
        let problems = outcomes.flatMap(\.problems)
        guard let first = problems.first else { return outcomes }
        throw ShortcutError.failed(Words.problems(first.message, count: problems.count))
    }
}

nonisolated enum ShortcutError: LocalizedError, CustomLocalizedStringResourceConvertible {
    case unknownServer
    case needsUser(String, String)
    case isFolder(String)
    case failed(String)

    var localizedStringResource: LocalizedStringResource {
        switch self {
        case .unknownServer: "Starport does not know this server any more. Choose another one."
        case .needsUser(let server, let reason):
            """
            Couldn't log in to “\(server)”: \(reason)

            Open Starport and connect to it there once. If it asks for a password, let Starport remember it.
            """
        case .isFolder(let name): "“\(name)” is a folder. Only files can be downloaded."
        case .failed(let message): "\(message)"
        }
    }

    var errorDescription: String? { String(localized: localizedStringResource) }
}
