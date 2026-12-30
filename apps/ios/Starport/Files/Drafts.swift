import Foundation
import StarportCore

/// Text that was changed but is not on the server yet. It survives whatever happens to the app.
nonisolated struct Draft: Codable, Sendable {
    let server: SavedServer
    let path: Data
    /// What was on the server when it was opened.
    let version: String?
    let file: TextFile
    let date: Date
}

final class Drafts {
    private let folder: URL

    init(folder: URL) { self.folder = folder }

    /// The same place goes by the same name, whatever the server is called.
    private func file(for path: RemotePath, on server: SavedServer) -> URL {
        let address = "\(server.kind.rawValue)://\(server.user)@\(server.host):\(server.port ?? 0)"
        // Connections that differ in these are not the same, see `isSameConnection`.
        let way = server.serverAddress.jumps.map { "\0\($0.server ?? "\($0.user)@\($0.host):\($0.port ?? 0)")" }.joined()
        let details = "\0\(server.region ?? "")\0\(server.kind == .sftp ? server.sshKey ?? "" : "")\(way)"
        let place = Data(address.utf8) + path.bytes + Data(details.utf8)
        let name = place.reduce(into: UInt64(14_695_981_039_346_656_037)) {
            $0 = ($0 ^ UInt64($1)) &* 1_099_511_628_211
        }
        return folder.appending(path: String(name, radix: 16) + ".json")
    }

    func draft(for path: RemotePath, on server: SavedServer) -> Draft? {
        var stored = StoredFile(file(for: path, on: server))
        guard let draft = stored.load(Draft.self),
            draft.path == path.bytes, draft.server.isSameConnection(as: server)
        else { return nil }
        return draft
    }

    func keep(_ draft: Draft) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try AppContext.excludeFromBackup(folder)
        try JSONEncoder().encode(draft).write(
            to: file(for: RemotePath(bytes: draft.path), on: draft.server),
            options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    func remove(for path: RemotePath, on server: SavedServer) {
        try? FileManager.default.removeItem(at: file(for: path, on: server))
    }
}

extension Drafts {
    /// Quick Look can annotate large files. Keep a file-system copy and publish the
    /// reference to it only once the copy is complete.
    struct Annotation: Codable {
        let server: SavedServer
        let path: Data
        let version: String?
        let id: UUID
    }

    private func annotationRecord(_ path: RemotePath, on server: SavedServer) -> URL {
        file(for: path, on: server).appendingPathExtension("annotation")
    }

    func annotation(for path: RemotePath, on server: SavedServer) throws -> Annotation? {
        let record = annotationRecord(path, on: server)
        do {
            let draft = try JSONDecoder().decode(Annotation.self, from: Data(contentsOf: record))
            guard draft.path == path.bytes, draft.server.isSameConnection(as: server) else {
                throw CocoaError(.fileReadCorruptFile)
            }
            return draft
        } catch CocoaError.fileReadNoSuchFile { return nil }
    }

    func contents(of draft: Annotation) -> URL { folder.appending(path: draft.id.uuidString) }

    func keepAnnotations(_ remote: RemoteFile) throws {
        let old = try annotation(for: remote.path, on: remote.server)
        let draft = Annotation(server: remote.server, path: remote.path.bytes, version: remote.version, id: UUID())
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try AppContext.excludeFromBackup(folder)
        let copy = contents(of: draft)
        do {
            try FileManager.default.copyItem(at: remote.local, to: copy)
            try JSONEncoder().encode(draft).write(
                to: annotationRecord(remote.path, on: remote.server),
                options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        } catch {
            try? FileManager.default.removeItem(at: copy)
            throw error
        }
        if let old { try? FileManager.default.removeItem(at: contents(of: old)) }
    }

    func removeAnnotations(for path: RemotePath, on server: SavedServer) throws {
        guard let draft = try annotation(for: path, on: server) else { return }
        try FileManager.default.removeItem(at: annotationRecord(path, on: server))
        try? FileManager.default.removeItem(at: contents(of: draft))
    }
}
