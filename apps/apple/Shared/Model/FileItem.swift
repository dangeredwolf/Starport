import Foundation
import StarportCore

nonisolated struct FileItem: Hashable, Sendable {
    /// What the server calls it. Not necessarily UTF-8, so use this and not `name` to refer to it.
    let rawName: Data
    let name: String
    let kind: EntryKind
    let size: UInt64?
    let modified: Date?
    let mode: UInt32?
    /// Of files, in lower case and without the dot. Empty if there is none.
    let fileExtension: String
    /// Like `rwxr-xr-x`.
    let permissions: String?
    /// Only of what a search has found, as it can be anywhere below the folder that is shown.
    let path: RemotePath?
    /// Which folder that is in, for the user to see.
    let location: String?

    init(_ entry: Entry) { self.init(entry, path: nil, location: nil) }

    init(_ hit: SearchHit) { self.init(hit.entry, path: hit.path, location: hit.location) }

    private init(_ entry: Entry, path: RemotePath?, location: String?) {
        rawName = entry.name
        name = entry.text
        kind = entry.kind
        size = entry.size
        modified = entry.modified
        mode = entry.mode
        fileExtension = entry.extension
        permissions = entry.permissions
        self.path = path
        self.location = location
    }

    var isFolder: Bool { kind == .directory }
    var isHidden: Bool { rawName.first == UInt8(ascii: ".") }
}

nonisolated struct FileOrder: Equatable, Sendable {
    enum Key: String, Sendable {
        case name, modified, size, kind, permissions
    }

    var key = Key.name
    var ascending = true
    var foldersOnTop = true

    /// Off the main thread, as comparing names the way Finder does takes a while.
    @concurrent
    func sort(_ items: [FileItem]) async -> [FileItem] {
        await sortedIndices(of: items).map { items[$0] }
    }

    @concurrent
    func sortedIndices(of items: [FileItem]) async -> [Int] {
        let kinds = key == .kind ? FileKinds.names(for: items) : [:]
        return items.indices.sorted { left, right in
            let (a, b) = (items[left], items[right])
            if foldersOnTop, a.isFolder != b.isFolder { return a.isFolder }
            let order: ComparisonResult = switch key {
            case .name: .orderedSame
            case .modified: compare(a.modified, b.modified)
            case .size: compare(a.isFolder ? nil : a.size, b.isFolder ? nil : b.size)
            case .kind: kinds[FileKinds.key(a), default: ""]
                .localizedStandardCompare(kinds[FileKinds.key(b), default: ""])
            case .permissions: compare(a.mode, b.mode)
            }
            // Equal rows go by name, always the same way up.
            if order == .orderedSame {
                let names = a.name.localizedStandardCompare(b.name)
                return names == (key == .name && !ascending ? .orderedDescending : .orderedAscending)
            }
            return order == (ascending ? .orderedAscending : .orderedDescending)
        }
    }

    /// What is not known sorts first, like the smallest value.
    private func compare<T: Comparable>(_ a: T?, _ b: T?) -> ComparisonResult {
        switch (a, b) {
        case (nil, nil): .orderedSame
        case (nil, _): .orderedAscending
        case (_, nil): .orderedDescending
        case (let a?, let b?): a == b ? .orderedSame : a < b ? .orderedAscending : .orderedDescending
        }
    }
}

// As the user gets to see it.
extension FileItem {
    var sizeText: String? {
        kind == .file ? size.map { Int64(clamping: $0).formatted(.byteCount(style: .file)) } : nil
    }

    var modifiedText: String? { modified.map(Self.dates.string) }

    private static let dates: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateStyle = .medium
        formatter.timeStyle = .short
        formatter.doesRelativeDateFormatting = true
        return formatter
    }()
}
