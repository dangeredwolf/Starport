import Foundation
import StarportCore

/// Shows the files of a server, and can go on as root there.
protocol SudoHost: AnyObject {
    /// The one in use, whether or not it has shown anything yet.
    var shownConnection: Connection? { get }

    /// Asks to enter sudo mode for `task`, such as “Deleting this”. Returns the connection to do it on, which
    /// is then the one that is shown.
    func enterSudo(on connection: Connection, for task: String?) async throws -> Connection
}

extension SudoHost {
    /// If the user has no permission for `task`, asks to enter sudo mode, and does it again there. So that
    /// has to be fine, even if some of it was done already.
    func change(
        on connection: Connection, _ task: String, action: (Connection) async throws -> Void
    ) async throws {
        do {
            try await action(connection)
        } catch let error as StarportError where error.kind == .permissionDenied && connection.canElevate {
            guard isShowing(connection) else { throw error }
            let elevated = try await enterSudo(on: connection, for: task)
            try Task.checkCancellation()
            try await action(elevated)
        }
    }

    /// Whether this is about `connection`, or about the same as root.
    func isShowing(_ connection: Connection) -> Bool {
        shownConnection === connection || shownConnection?.ordinary === connection
    }

    /// The connection to go on with after something that may have needed sudo mode.
    func current(_ connection: Connection) -> Connection {
        isShowing(connection) ? shownConnection ?? connection : connection
    }

    /// Moves things to another folder of the same server. Never replaces anything.
    func moveWithinServer(
        _ files: [(path: RemotePath, item: FileItem)], to folder: RemotePath, of connection: Connection
    ) async throws {
        var rest = files
        var touched: Set<RemotePath> = [folder]
        defer { touched.forEach(current(connection).changed) }
        let what = Words.nameOrCount(files.map(\.item.name))
        try await change(
            on: connection, String(localized: "Moving \(what) to “\(folder.displayName)”")
        ) { connection in
            // Those that were moved already are not in the way of doing the rest as root.
            while let (path, item) = rest.first {
                let new = folder.child(name: item.rawName)
                try await connection.session.rename(path, item.kind, to: new)
                connection.moved(path, to: new, isFolder: item.isFolder)
                touched.insert(path.parent())
                rest.removeFirst()
            }
        }
    }
}
