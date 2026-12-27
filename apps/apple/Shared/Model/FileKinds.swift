import Foundation
import StarportCore
import UniformTypeIdentifiers

/// Descriptions, by file name extension. Icons are up to each app. A server's files are not here to look at, so
/// the extension is all there is to go by.
enum FileKinds {
    /// Everything that looks alike shares a key.
    nonisolated static func key(_ item: FileItem) -> String {
        switch item.kind {
        case .directory: "/folder"
        case .symlink: "/link." + item.fileExtension
        case .file, .other: item.fileExtension
        }
    }

    nonisolated static func names(for items: [FileItem]) -> [String: String] {
        var names: [String: String] = [:]
        for item in items where names[key(item)] == nil {
            names[key(item)] = describe(item)
        }
        return names
    }

    nonisolated private static func describe(_ item: FileItem) -> String {
        switch item.kind {
        case .directory: return UTType.folder.localizedDescription.map(capitalized) ?? String(localized: "Folder")
        case .symlink: return String(localized: "Link", comment: "A kind of file")
        case .file, .other: break
        }
        let type = UTType(filenameExtension: item.fileExtension)
        if let type, !type.isDynamic, let description = type.localizedDescription {
            return capitalized(description)
        }
        return item.fileExtension.isEmpty
            ? String(localized: "Document")
            : String(localized: "\(item.fileExtension.uppercased()) file", comment: "Such as “TOML file”")
    }

    /// The system says "folder" and "text", where Finder says "Folder".
    nonisolated private static func capitalized(_ text: String) -> String {
        text.prefix(1).localizedUppercase + text.dropFirst()
    }

    private static var descriptions: [String: String] = [:]

    static func description(of item: FileItem) -> String {
        let key = key(item)
        if let known = descriptions[key] { return known }
        let description = describe(item)
        descriptions[key] = description
        return description
    }
}
