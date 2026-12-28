import Foundation
import StarportCore

/// A row in the file list, and what is inside it once it has been opened.
final class FileNode: NSObject {
    fileprivate(set) var item: FileItem
    private(set) weak var parent: FileNode?
    /// Set only for the folder being shown and what a search has found, which all other paths are
    /// derived from.
    private let root: RemotePath?
    private var revision = 0
    /// In order. `nil` until loaded.
    private(set) var children: [FileNode]?
    /// The children that are not filtered out.
    private(set) var visible: [FileNode] = []

    init(root: RemotePath) {
        self.root = root
        item = FileItem(folder: root)
    }

    /// What a search has found has no parent, as that is not shown.
    private init(_ item: FileItem, parent: FileNode) {
        self.item = item
        self.parent = item.path == nil ? parent : nil
        root = item.path
    }

    var path: RemotePath {
        root ?? parent?.path.child(name: item.rawName) ?? .root
    }

    /// The one it is in, all the way up.
    var outermost: FileNode {
        var node = self
        while let parent = node.parent { node = parent }
        return node
    }

    private struct Key: Hashable {
        let name: Data
        let isFolder: Bool

        init(_ item: FileItem) {
            // Several folders may have something with the same name in them.
            name = item.path?.bytes ?? item.rawName
            isFolder = item.isFolder
        }
    }

    /// Takes over a new listing. Nodes of things that are still there stay the same, which keeps
    /// folders open.
    func update(_ items: [FileItem]) {
        revision += 1
        let old = Dictionary(
            (children ?? []).map { (Key($0.item), $0) }
        ) { first, _ in first }
        children = items.map { item in
            if let node = old[Key(item)] {
                node.item = item
                return node
            }
            return FileNode(item, parent: self)
        }
    }

    /// Sorting changes only the order. Keep the nodes and their expanded subtrees.
    func rearrange(_ order: FileOrder, ifCurrent: () -> Bool) async -> Bool {
        guard let children else { return false }
        let before = revision
        let indices = await order.sortedIndices(of: children.map(\.item))
        guard revision == before, ifCurrent() else { return false }
        self.children = indices.map { children[$0] }
        revision += 1
        return true
    }

    /// Decides anew what is visible, here and further down.
    func filter(_ isIncluded: (FileItem) -> Bool) {
        visible = (children ?? []).filter { isIncluded($0.item) }
        for child in children ?? [] where child.children != nil { child.filter(isIncluded) }
    }

    /// This and everything loaded further down.
    var loadedFolders: [FileNode] {
        guard let children else { return [] }
        var folders = [self]
        for child in children where child.children != nil {
            folders.append(contentsOf: child.loadedFolders)
        }
        return folders
    }
}

extension FileItem {
    nonisolated fileprivate init(folder: RemotePath) {
        self.init(
            Entry(
                name: folder.name() ?? Data(), text: folder.displayName, extension: "", kind: .directory, size: nil,
                modified: nil, mode: nil, permissions: nil))
    }
}
