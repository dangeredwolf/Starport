import Foundation
import Quartz
import StarportCore
import UniformTypeIdentifiers
import os

/// Something on a server, as Quick Look gets to see it. That only works with local files, so it has
/// to be downloaded first.
final class FilePreview: NSObject {
    enum State {
        /// Nobody has asked for it yet.
        case waiting
        case loading(Job)
        case ready
        /// Larger than what is downloaded without asking.
        case tooLarge
        /// A folder, or something else that is not a file.
        case unavailable
        case failed(any Error)
    }

    /// Tells versions of a file apart, as far as the listing does.
    struct Key: Hashable {
        let server: SavedServer
        let path: RemotePath
        let item: FileItem
    }

    let key: Key
    private let connection: Connection
    private(set) var state = State.waiting

    // Quick Look asks for these on threads of its own.
    nonisolated private let title: String
    nonisolated private let file = OSAllocatedUnfairLock<URL?>(initialState: nil)

    init(of path: RemotePath, _ item: FileItem, on connection: Connection) {
        key = Key(server: connection.server, path: path, item: item)
        self.connection = connection
        title = item.name
    }

    var item: FileItem { key.item }

    /// Finds out what can be said without asking the server.
    func look(in cache: PreviewCache, limit: UInt64) {
        if case .ready = state, let file = previewItemURL, FileManager.default.fileExists(atPath: file.path) {
            return
        }
        startOver()
        switch item.kind {
        case .directory, .other: state = .unavailable
        case .file, .symlink:
            if let known = cache.file(for: key) {
                show(known)
            } else if item.kind == .file, let size = item.size, size > limit {
                state = .tooLarge
            }
        }
    }

    func startOver() { state = .waiting }

    /// Without a limit, the file is downloaded however large it is. Whoever cancels this has to call
    /// `startOver`, as by the time it notices, the next download may have begun.
    func load(into cache: PreviewCache, limit: UInt64?) async {
        do {
            let folder = try cache.makeFolder()
            do {
                let target = folder.appending(path: item.name)
                let job = connection.session.fetch(remote: key.path, local: target.path, limit: limit)
                state = .loading(job)
                _ = try await job.run()
                let readable = await Self.makeReadable(target)
                try Task.checkCancellation()
                cache.keep(readable, for: key)
                show(readable)
            } catch {
                try? FileManager.default.removeItem(at: folder)
                throw error
            }
        } catch {
            var state = State.failed(error)
            if (error as? StarportError)?.kind == .tooLarge {
                state = .tooLarge
            } else if item.kind == .symlink, (try? await connection.session.isFolder(key.path)) == true {
                state = .unavailable
            }
            if !Task.isCancelled { self.state = state }
        }
    }

    private func show(_ local: URL) {
        file.withLock { $0 = local }
        state = .ready
    }

    /// Quick Look goes by the name of a file. Of most that are on servers, such as `nginx.conf` or
    /// `Dockerfile`, it would only show the icon. So text is given a name that says that it is.
    private static func makeReadable(_ file: URL) async -> URL {
        var file = file
        if !isShown(file.lastPathComponent), await TextFiles.looksLikeText(file) {
            let text = file.appendingPathExtension("txt")
            if (try? FileManager.default.moveItem(at: file, to: text)) != nil { file = text }
        }
        // The panel offers to open it in other apps. Changes made there would not get to the server,
        // so it is better if they notice right away.
        try? FileManager.default.setAttributes([.posixPermissions: 0o400], ofItemAtPath: file.path)
        return file
    }

    /// Whether Quick Look has more to show of files with such a name than their text.
    static func isShown(_ name: String) -> Bool {
        guard let type = UTType(filenameExtension: (name as NSString).pathExtension) else { return false }
        let shown: [UTType] = [
            .plainText, .json, .html, .rtf, .delimitedText, .image, .pdf, .x509Certificate, .vCard,
            .calendarEvent, .threeDContent,
        ]
        return shown.contains(where: type.conforms)
    }
}

extension FilePreview: nonisolated QLPreviewItem {
    /// Until there is one, the panel shows that it is waiting.
    nonisolated var previewItemURL: URL! { file.withLock { $0 } }
    nonisolated var previewItemTitle: String! { title }
}

/// Files that were downloaded to be looked at. The latest stay for as long as Starport runs, as people
/// go back and forth between files.
final class PreviewCache {
    /// In bytes. The one in use stays in any case.
    var capacity: UInt64 = 1_000_000_000

    private struct Entry {
        let key: FilePreview.Key
        let file: URL
        let size: UInt64
    }

    private let folder: URL
    /// The one used last comes last.
    private var entries: [Entry] = []

    init() {
        folder = FileManager.default.temporaryDirectory.appending(path: "Starport Previews \(UUID().uuidString)")
    }

    deinit {
        try? FileManager.default.removeItem(at: folder)
    }

    func file(for key: FilePreview.Key) -> URL? {
        // Links stay as they are when the file they lead to changes. And without a date there is no
        // telling whether a file did.
        guard key.item.kind == .file, key.item.modified != nil,
            let index = entries.firstIndex(where: { $0.key == key }),
            FileManager.default.fileExists(atPath: entries[index].file.path)
        else { return nil }
        entries.append(entries.remove(at: index))
        return entries.last?.file
    }

    /// For one file. Whoever asked for it removes it if there is nothing to keep.
    func makeFolder() throws -> URL {
        let own = folder.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(
            at: own, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        return own
    }

    /// Takes over a file in a folder from `makeFolder`.
    func keep(_ file: URL, for key: FilePreview.Key) {
        for entry in entries where entry.key == key { remove(entry) }
        entries.removeAll { $0.key == key }
        let size = (try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        entries.append(Entry(key: key, file: file, size: UInt64(size)))
        while entries.count > 1, entries.map(\.size).reduce(0, +) > capacity { remove(entries.removeFirst()) }
    }

    private func remove(_ entry: Entry) {
        try? FileManager.default.removeItem(at: entry.file.deletingLastPathComponent())
    }

    func removeAll() {
        entries = []
        try? FileManager.default.removeItem(at: folder)
    }
}
