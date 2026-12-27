import FileProvider
import StarportCore
import UniformTypeIdentifiers

/// A file or folder on a server, as the Files app gets to know it.
nonisolated final class ProvidedItem: NSObject, NSFileProviderItem {
    let item: MirrorItem
    /// Buckets and shares are managed elsewhere, so nothing can be done to them, or next to them.
    private let isFixed: Bool

    static let root: Int64 = 0

    init(_ item: MirrorItem, hasTopList: Bool) {
        self.item = item
        isFixed = item.id == Self.root || hasTopList && item.parent == Self.root
        takesFiles = item.isFolder && !(hasTopList && item.id == Self.root)
    }

    private let takesFiles: Bool

    static func identifier(_ id: Int64) -> NSFileProviderItemIdentifier {
        id == root ? .rootContainer : NSFileProviderItemIdentifier(String(id))
    }

    /// `nil` for the trash, which no server has, and for anything else that is not from here.
    static func id(_ identifier: NSFileProviderItemIdentifier) -> Int64? {
        identifier == .rootContainer ? root : Int64(identifier.rawValue)
    }

    var itemIdentifier: NSFileProviderItemIdentifier { Self.identifier(item.id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { Self.identifier(item.parent) }
    /// The system insists on one for the root as well, although it shows that of the domain instead.
    var filename: String {
        item.id == Self.root ? String(localized: "Server") : String(decoding: item.name, as: UTF8.self)
    }

    var contentType: UTType {
        item.isFolder ? .folder : UTType(filenameExtension: (filename as NSString).pathExtension) ?? .data
    }

    var capabilities: NSFileProviderItemCapabilities {
        var capabilities: NSFileProviderItemCapabilities = item.isFolder ? .allowsContentEnumerating : .allowsReading
        if !item.isFolder { capabilities.insert(.allowsWriting) }
        if takesFiles { capabilities.insert(.allowsAddingSubItems) }
        if !isFixed { capabilities.formUnion([.allowsRenaming, .allowsReparenting, .allowsDeleting]) }
        return capabilities
    }

    var documentSize: NSNumber? { item.isFolder ? nil : item.size.map { NSNumber(value: $0) } }
    var contentModificationDate: Date? { item.modified }

    var itemVersion: NSFileProviderItemVersion {
        // Empty ones stand for not being known, which this is not.
        NSFileProviderItemVersion(
            contentVersion: Data((item.isFolder ? "folder" : item.version).utf8),
            metadataVersion: Data(String(item.revision).utf8))
    }
}

extension NSFileProviderItemVersion {
    /// What the core knows this version of a file by.
    nonisolated var base: String { String(decoding: contentVersion, as: UTF8.self) }
}
