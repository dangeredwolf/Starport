import StarportCore
import UIKit

/// A file on a server and its copy here, to be looked at and changed.
final class RemoteFile {
    /// The sudo mode that this goes through, for as long as it lasts.
    var elevated: Connection? {
        get { sudo?.isClosed == false ? sudo : nil }
        set { sudo = newValue }
    }
    private var sudo: Connection?
    /// Asks to enter sudo mode for something that the user has no permission for. Nothing if that is not
    /// possible.
    var enterSudo: (_ task: String) async throws -> Connection? = { _ in nil }
    private let app: AppContext
    let server: SavedServer
    private(set) var path: RemotePath
    let name: String
    /// What the server had when it was the same as here. `nil` if there was no such file.
    private(set) var version: String?
    private let staging: Staging
    /// Whether the copy is what `version` stands for.
    private var isCurrent = false
    private var job: Job?
    var annotations: Drafts { Drafts(folder: app.draftFolder) }
    var savingAnnotations: Task<Void, Never>?

    /// There may be several windows and several recent-file lists, but only one draft per file.
    private static let openFiles = NSHashTable<RemoteFile>.weakObjects()
    weak var editor: UIViewController?
    private var opening = false

    static func beginOpening(
        _ path: RemotePath, named name: String, on server: SavedServer, in recent: RecentFiles
    ) async throws -> RemoteFile {
        func matches(_ file: RemoteFile) -> Bool {
            file.path == path && file.server.isSameConnection(as: server)
        }
        while let saving = openFiles.allObjects.filter(matches).compactMap(\.savingAnnotations).first {
            await saving.value
            try Task.checkCancellation()
        }
        let file = try recent.file(path, named: name, on: server)
        try file.beginOpening()
        return file
    }

    func beginOpening() throws {
        guard !Self.openFiles.allObjects.contains(where: {
            $0.path == path && $0.server.isSameConnection(as: server)
                && ($0.opening || $0.editor?.presentingViewController != nil || $0.savingAnnotations != nil)
        }) else {
            throw StarportError.Failed(
                kind: .alreadyExists, message: String(localized: "“\(name)” is already open in another window."))
        }
        opening = true
        Self.openFiles.add(self)
    }

    func endOpening() { opening = false }

    func restore(_ draft: Drafts.Annotation) throws {
        let temporary = staging.folder.appending(path: UUID().uuidString)
        try FileManager.default.copyItem(at: annotations.contents(of: draft), to: temporary)
        guard rename(temporary.path, local.path) == 0 else { throw CocoaError(.fileWriteUnknown) }
        resume(from: draft.version)
    }

    init(_ path: RemotePath, named name: String, on server: SavedServer, app: AppContext) throws {
        self.app = app
        self.server = server
        self.path = path
        self.name = name
        staging = try Staging()
        try FileManager.default.createDirectory(at: content, withIntermediateDirectories: true)
    }

    private var content: URL { staging.folder.appending(path: "file") }
    var local: URL { content.appending(path: name) }
    private var incoming: URL { staging.folder.appending(path: "incoming") }
    private var outgoing: URL { staging.folder.appending(path: "outgoing") }

    var totals: Totals? { job?.totals() }

    /// Makes sure that the copy is what the server has.
    func prepare() async throws {
        let session = try (elevated ?? app.connections.reopen(server)).session
        if isCurrent, let version, FileManager.default.fileExists(atPath: local.path),
            try await session.version(path) == version
        {
            return
        }
        isCurrent = false
        let outcome = try await run(session.fetch(remote: path, local: incoming.path))
        try? FileManager.default.removeItem(at: local)
        try FileManager.default.moveItem(at: incoming, to: local)
        version = outcome.version
        isCurrent = true
    }

    private func run(_ job: Job) async throws -> Outcome {
        self.job = job
        defer { self.job = nil }
        return try await job.run()
    }

    // MARK: Saving

    /// Picks up something that was started from an earlier version. If the server has another one by
    /// now, saving will find out.
    func resume(from version: String?) {
        self.version = version
        isCurrent = false
    }

    /// Creates a new file on the server, failing with `.alreadyExists` if anything is there already.
    func create(_ data: Data) async throws {
        try data.write(to: local)
        try await store(expecting: nil)
    }

    /// Fails with `.remoteChanged` or `.alreadyExists` if the server does not have what was opened.
    func store(_ data: Data) async throws {
        try data.write(to: local)
        try await store()
    }

    /// Uploads the copy, which was changed.
    func store() async throws {
        try await store(expecting: version)
    }

    /// Uploads the copy, requiring the server to still match `expected` (or be absent if `nil`).
    func store(expecting expected: String?) async throws {
        isCurrent = false
        try await upload { $0.store(local: $1, remote: self.path, expected: expected) }
    }

    /// Under another name, next to what the server has. From then on, this is about that file.
    func storeCopy() async throws {
        isCurrent = false
        try await upload { $0.storeCopy(local: $1, remote: self.path) }
    }

    private func upload(_ makeJob: (Session, String) -> Job) async throws {
        let connection = try elevated ?? app.connections.reopen(server)
        // The copy may change again before this is over.
        try? FileManager.default.removeItem(at: outgoing)
        try FileManager.default.copyItem(at: local, to: outgoing)
        defer { try? FileManager.default.removeItem(at: outgoing) }
        let activity = BackgroundTime("Saving \(name)")
        defer { activity.end() }
        let outcome = try await run(makeJob(connection.session, outgoing.path))
        if let stored = outcome.remote { path = stored }
        version = outcome.version
        isCurrent = FileManager.default.contentsEqual(atPath: local.path, andPath: outgoing.path)
        connection.changed(path.parent())
    }

    /// What the server currently has at `path`, without changing this file's base version.
    /// `nil` if the file is no longer on the server.
    func remoteVersion() async throws -> String? {
        do {
            return try await (elevated ?? app.connections.reopen(server)).session.version(path)
        } catch let error as StarportError where error.kind == .notFound {
            return nil
        }
    }
}

extension UIViewController {
    /// Saves `file`, and asks what to do if the server has something else by now. Returns whether it
    /// was saved.
    func save(_ file: RemoteFile, _ store: () async throws -> Void) async throws -> Bool {
        do {
            do {
                try await store()
            } catch let error as StarportError where error.kind == .permissionDenied && file.elevated == nil {
                guard let elevated = try await file.enterSudo(
                    String(localized: "Saving “\(file.path.text)”")
                ) else { throw error }
                file.elevated = elevated
                try await store()
            }
            return true
        } catch let error as StarportError where error.kind == .remoteChanged || error.kind == .alreadyExists {
            while true {
                let current = try await file.remoteVersion()
                let exists = current != nil
                let question = Question(
                    symbol: "arrow.triangle.branch",
                    title: exists
                        ? String(localized: "“\(file.name)” was changed on the server")
                        : String(localized: "“\(file.name)” is no longer on the server"),
                    message: exists
                        ? String(localized: "“Keep Both” saves your copy under a new name.")
                        : String(localized: "Saving will recreate the file on the server."),
                    choices: exists
                        ? [.init(title: String(localized: "Keep Both")),
                            .init(title: String(localized: "Replace Their Version"), isDestructive: true)]
                        : [.init(title: String(localized: "Save Anyway"))])
                guard let choice = await ask(question)?.choice else { return false }
                do {
                    if exists, choice == 0 {
                        try await file.storeCopy()
                    } else {
                        try await file.store(expecting: current)
                    }
                    return true
                } catch let error as StarportError where error.kind == .remoteChanged || error.kind == .alreadyExists {
                    continue
                }
            }
        }
    }
}

/// The files that were opened last, as people go back and forth between them.
final class RecentFiles {
    private let app: AppContext
    private var files: [RemoteFile] = []

    init(app: AppContext) { self.app = app }

    func file(_ path: RemotePath, named name: String, on server: SavedServer) throws -> RemoteFile {
        let known = files.first { $0.path == path && $0.server.isSameConnection(as: server) }
        let file = try known ?? RemoteFile(path, named: name, on: server, app: app)
        remember(file)
        return file
    }

    func remember(_ file: RemoteFile) {
        files.removeAll { $0 === file || ($0.path == file.path && $0.server.isSameConnection(as: file.server)) }
        files.append(file)
        if files.count > 10 { files.removeFirst() }
    }
}

/// Asks iOS for a moment to finish something, should the user leave the app.
final class BackgroundTime {
    private var id = UIBackgroundTaskIdentifier.invalid

    init(_ name: String, onEnd: @escaping () -> Void = {}) {
        id = UIApplication.shared.beginBackgroundTask(withName: name) { [weak self] in
            MainActor.assumeIsolated {
                onEnd()
                self?.end()
            }
        }
    }

    func end() {
        guard id != .invalid else { return }
        UIApplication.shared.endBackgroundTask(id)
        id = .invalid
    }
}
