import Foundation
import StarportCore

// The generated declarations, made pleasant to use from Swift.

nonisolated extension StarportError {
    var kind: ErrorKind {
        switch self {
        case .Failed(let kind, _): kind
        }
    }

    var message: String {
        switch self {
        case .Failed(_, let message): message
        }
    }

    var isTransient: Bool { kind.isTransient }
}

nonisolated extension ErrorKind {
    /// The connection is at fault, so trying again may help.
    var isTransient: Bool { [.connectionLost, .timedOut, .unreachable].contains(self) }
}

nonisolated extension StarportError: @retroactive LocalizedError {
    public var errorDescription: String? { message }
}

nonisolated extension Error {
    var isCancellation: Bool {
        self is CancellationError || (self as? StarportError)?.kind == .cancelled
    }
}

nonisolated extension RemotePath {
    static let root = RemotePath("/")

    init(_ text: String) {
        self.init(bytes: Data(text.utf8))
    }

    /// For display only: names that are not UTF-8 do not survive this.
    var text: String { String(decoding: bytes, as: UTF8.self) }

    var displayName: String {
        name().map { String(decoding: $0, as: UTF8.self) } ?? "/"
    }

    var ancestry: [RemotePath] { ancestry() }

    func isInside(_ folder: RemotePath) -> Bool { isInside(folder: folder) }
}

/// Runs a call into the core so that cancelling the Swift task also stops the Rust side.
nonisolated func cancellable<T>(
    _ call: (Cancellation) async throws -> T
) async throws -> T {
    let cancellation = Cancellation()
    return try await withTaskCancellationHandler {
        try await call(cancellation)
    } onCancel: {
        cancellation.cancel()
    }
}

nonisolated extension Session {
    func home() async throws -> RemotePath {
        try await cancellable { try await home(cancellation: $0) }
    }

    func startFolder(_ folder: String) async throws -> RemotePath {
        try await cancellable { try await startFolder(folder: folder, cancellation: $0) }
    }

    func contents(of folder: RemotePath, fresh: Bool) async throws -> Listing {
        try await cancellable { try await contents(folder: folder, fresh: fresh, cancellation: $0) }
    }

    func isFolder(_ path: RemotePath) async throws -> Bool {
        try await cancellable { try await isFolder(path: path, cancellation: $0) }
    }

    func resolve(_ path: RemotePath) async throws -> RemotePath {
        try await cancellable { try await resolve(path: path, cancellation: $0) }
    }

    func version(_ path: RemotePath) async throws -> String {
        try await cancellable { try await version(path: path, cancellation: $0) }
    }

    /// An address where anyone can download a file for this many hours.
    func link(to path: RemotePath, hours: Int) async throws -> String {
        try await cancellable { try await link(path: path, seconds: UInt64(hours) * 60 * 60, cancellation: $0) }
    }

    func makeFolder(_ path: RemotePath) async throws {
        try await cancellable { try await makeFolder(path: path, cancellation: $0) }
    }

    /// Creates a folder with a Cryptomator vault in it, which is open from then on.
    func createVault(_ folder: RemotePath, password: String, remember: Bool) async throws {
        try await cancellable {
            try await createVault(folder: folder, password: password, remember: remember, cancellation: $0)
        }
    }

    func symlink(_ path: RemotePath, target: String) async throws {
        try await cancellable { try await symlink(path: path, target: target, cancellation: $0) }
    }

    func rename(_ from: RemotePath, _ kind: EntryKind, to: RemotePath) async throws {
        try await cancellable { try await rename(from: from, kind: kind, to: to, cancellation: $0) }
    }

    /// The permissions that files have, all in one.
    func modes(of paths: [RemotePath]) async throws -> ModeEdit {
        try await cancellable { try await modes(paths: paths, cancellation: $0) }
    }

    /// Goes on with the others if one of them cannot be changed.
    func setModes(of paths: [RemotePath], to edit: ModeEdit) async throws {
        try await cancellable { try await setModes(paths: paths, edit: edit, cancellation: $0) }
    }
}

nonisolated extension Search {
    /// Waits for something newer than `state`, for as long as it takes.
    func changed(after state: SearchState) async throws -> SearchState {
        try await cancellable { try await changed(revision: state.revision, cancellation: $0) }
    }
}

nonisolated extension SearchState {
    /// Why it ended early, unless the user wanted that.
    var problem: String? { failure.flatMap { $0.kind == .cancelled ? nil : $0.message } }

    /// It has looked everywhere.
    var isComplete: Bool { !isRunning && !isPartial && missed == 0 && failure == nil }

    /// How much was found.
    var summary: String {
        isPartial ? Words.firstResults(hits.count) : Words.results(hits.count)
    }

    /// What the user should know about folders that nobody has looked into.
    var warning: String? {
        if let problem { return String(localized: "The search was interrupted: \(problem)") }
        return missed > 0 ? Words.notSearched(Int(missed)) : nil
    }
}

nonisolated extension Job {
    func run() async throws -> Outcome {
        try await cancellable { try await run(cancellation: $0) }
    }
}

nonisolated extension Hashing {
    func calculate() async throws -> Hashes {
        try await cancellable { try await calculate(cancellation: $0) }
    }
}

nonisolated extension HashProgress {
    var fraction: Double? { permille.map { Double($0) / 1000 } }

    var text: String {
        isDownloading ? String(localized: "Downloading to calculate the hash…") : String(localized: "Calculating…")
    }
}

nonisolated extension Hashes {
    var origin: String {
        byServer ? String(localized: "Calculated on the server") : String(localized: "Calculated after downloading")
    }
}
