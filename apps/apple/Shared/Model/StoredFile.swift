import Foundation

/// A small file that belongs to the app. What cannot be read is never overwritten, as it may be repairable.
nonisolated struct StoredFile: Sendable {
    let url: URL
    /// There is something in it that nobody has seen, so it has to be moved before anything else is saved.
    private var isUnread = false

    init(_ url: URL) { self.url = url }

    /// `nil` if there is no such file, or if it cannot be read.
    mutating func load<Content: Decodable>(_ type: Content.Type) -> Content? {
        let data: Data
        do {
            data = try Data(contentsOf: url)
        } catch CocoaError.fileReadNoSuchFile {
            return nil
        } catch {
            // It stays where it is, as the next time may be better.
            NSLog("Cannot read %@: %@", url.path, "\(error)")
            isUnread = true
            return nil
        }
        do {
            return try JSONDecoder().decode(type, from: data)
        } catch {
            NSLog("Cannot make sense of %@: %@", url.path, "\(error)")
            isUnread = true
            do { try setAside() } catch { NSLog("Cannot move %@: %@", url.path, "\(error)") }
            return nil
        }
    }

    mutating func save(_ content: some Encodable, formatting: JSONEncoder.OutputFormatting = []) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = formatting
        let data = try encoder.encode(content)
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        if isUnread { try setAside() }
        try data.write(to: url, options: .atomic)
    }

    private mutating func setAside() throws {
        guard FileManager.default.fileExists(atPath: url.path) else {
            isUnread = false
            return
        }
        let folder = url.deletingLastPathComponent()
        let name = url.deletingPathExtension().lastPathComponent
        let ext = url.pathExtension.isEmpty ? "json" : url.pathExtension
        var number = 1
        while true {
            let suffix = number == 1 ? "damaged" : "damaged \(number)"
            let damaged = folder.appending(path: "\(name) (\(suffix)).\(ext)")
            do {
                try FileManager.default.moveItem(at: url, to: damaged)
                isUnread = false
                return
            } catch CocoaError.fileWriteFileExists {
                number += 1
            }
        }
    }
}
