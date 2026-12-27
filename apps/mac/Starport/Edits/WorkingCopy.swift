import CryptoKit
import Foundation
import StarportCore

/// A file from a server that is open on this Mac, and all there is to know to send it back. It has
/// a folder to itself, which outlives the app, so that no change is lost when Starport quits early.
nonisolated struct WorkingCopy: Codable, Sendable {
    let id: UUID
    /// As it was then. The one in the sidebar may since lead elsewhere.
    let server: SavedServer
    /// Where the file belongs on the server.
    var path: Data
    /// Relative to the folder. Apps show the name, and often that of the folder it is in, which is
    /// why that is called like the server.
    let file: String
    /// What the server had when the two were last the same. Without one it has no such file.
    var version: String?
    /// The content back then. Without one the file was never downloaded.
    var digest: String?
    /// When it was last opened or uploaded.
    var used: Date

    init(of path: RemotePath, named name: String, on server: SavedServer) {
        id = UUID()
        self.server = server
        self.path = path.bytes
        file = Self.folderName(for: server) + "/" + name
        used = .now
    }

    private static func folderName(for server: SavedServer) -> String {
        let name = server.title.map { "/:".contains($0) || $0.isNewline ? "-" : $0 }
        let visible = String(name).drop { $0 == "." || $0 == " " }.prefix(60)
        return visible.isEmpty ? String(localized: "Server") : String(visible)
    }

    private static let recordName = "edit.json"

    static func load(from folder: URL) throws -> WorkingCopy {
        try JSONDecoder().decode(
            WorkingCopy.self, from: Data(contentsOf: folder.appending(path: recordName)))
    }

    func save(in folder: URL) throws {
        try JSONEncoder().encode(self).write(
            to: folder.appending(path: Self.recordName), options: .atomic)
    }

    /// Whether there is anything in the folder that Starport did not put there, such as something
    /// saved under another name.
    func hasCompany(in folder: URL) -> Bool {
        let entries = try? FileManager.default.contentsOfDirectory(
            at: folder.appending(path: file).deletingLastPathComponent(), includingPropertiesForKeys: [.isDirectoryKey])
        let own = (file as NSString).lastPathComponent
        return (entries ?? []).contains { entry in
            // Swift compares names no matter how their accents are encoded.
            if entry.lastPathComponent == own { return false }
            let isFolder = (try? entry.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
            return isFolder || !Self.isBackup(entry.lastPathComponent, of: own)
        }
    }

    /// Whether an editor or the system leaves a file of that name behind while `own` is being edited. This has
    /// to be exact, as everything else may be somebody's work.
    private static func isBackup(_ name: String, of own: String) -> Bool {
        if [".DS_Store", "Thumbs.db", "desktop.ini"].contains(name) { return true }
        // Microsoft Office, which replaces the beginning of the name: `~$port.docx` and `~WRL0001.tmp`.
        if name.hasPrefix("~$"), (name as NSString).pathExtension == (own as NSString).pathExtension { return true }
        if name.hasPrefix("~WR"), name.hasSuffix(".tmp") { return true }
        let known = [
            "\(own)~", "\(own).bak", "\(own).tmp", "#\(own)#", ".#\(own)", ".~lock.\(own)#", "._\(own)", ".\(own).un~",
        ]
        if known.contains(name) { return true }
        // Vim goes on with `.swo` and so on if there is a `.swp` already.
        let swap = ".\(own).sw"
        return name.hasPrefix(swap) && name.count == swap.count + 1
    }

    // MARK: Reading

    @concurrent
    static func digest(of file: URL) async throws -> String {
        let handle = try FileHandle(forReadingFrom: file)
        defer { try? handle.close() }
        var hash = SHA256()
        while let data = try handle.read(upToCount: 1 << 20), !data.isEmpty {
            try Task.checkCancellation()
            hash.update(data: data)
        }
        return hash.finalize().map { String(format: "%02x", $0) }.joined()
    }

    /// Editors may save again at any time, so what is uploaded is a copy. That takes no time or
    /// space on the disks Macs have today. Returns its digest.
    @concurrent
    static func copy(_ file: URL, to copy: URL) async throws -> String {
        try? FileManager.default.removeItem(at: copy)
        try FileManager.default.copyItem(at: file, to: copy)
        return try await digest(of: copy)
    }
}

nonisolated extension FileStamp {
    /// `nil` if there is no such file.
    init?(_ file: URL) {
        var info = stat()
        guard file.withUnsafeFileSystemRepresentation({ $0.map { stat($0, &info) } ?? -1 }) == 0 else {
            return nil
        }
        self.init(
            file: info.st_ino, size: UInt64(info.st_size),
            written: Int64(info.st_mtimespec.tv_sec) &* 1_000_000_000 &+ Int64(info.st_mtimespec.tv_nsec))
    }
}
