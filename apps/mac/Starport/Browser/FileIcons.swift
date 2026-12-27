import AppKit
import StarportCore
import UniformTypeIdentifiers

/// The icons that Finder would show.
extension FileKinds {
    private static var icons: [String: NSImage] = [:]

    static func icon(for item: FileItem) -> NSImage {
        let key = key(item)
        if let known = icons[key] { return known }
        let type: UTType = switch item.kind {
        case .directory: .folder
        case .file, .other, .symlink: UTType(filenameExtension: item.fileExtension) ?? .data
        }
        var icon = NSWorkspace.shared.icon(for: type)
        if item.kind == .symlink { icon = withLinkBadge(icon) }
        icons[key] = icon
        return icon
    }

    static let folderIcon = NSWorkspace.shared.icon(for: .folder)

    private static let linkBadge = NSImage(
        contentsOfFile: "/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/AliasBadgeIcon.icns")

    private static func withLinkBadge(_ icon: NSImage) -> NSImage {
        guard let linkBadge else { return icon }
        return NSImage(size: icon.size, flipped: false) { bounds in
            icon.draw(in: bounds)
            linkBadge.draw(in: bounds)
            return true
        }
    }
}

extension NSWorkspace {
    /// What Finder shows for a file or an app, in the size for menus.
    func menuIcon(for file: URL) -> NSImage {
        let icon = self.icon(forFile: file.path)
        icon.size = NSSize(width: 16, height: 16)
        return icon
    }
}
