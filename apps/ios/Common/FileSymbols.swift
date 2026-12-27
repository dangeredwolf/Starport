import StarportCore
import UIKit
import UniformTypeIdentifiers

extension FileKinds {
    struct Symbol {
        let name: String
        let color: UIColor
    }

    private static let folderSymbol = Symbol(name: "folder.fill", color: .tintColor)

    private static var symbols: [String: Symbol] = [:]

    static func symbol(for item: FileItem) -> Symbol {
        let key = key(item)
        if let known = symbols[key] { return known }
        let symbol = switch item.kind {
        case .directory: folderSymbol
        case .symlink: Symbol(name: "link", color: .secondaryLabel)
        case .file, .other: symbol(forExtension: item.fileExtension)
        }
        symbols[key] = symbol
        return symbol
    }

    /// The first that fits. Special kinds come before the ones that they are a kind of.
    private static let known: [(UTType, Symbol)] = [
        (.pdf, Symbol(name: "doc.richtext.fill", color: .systemRed)),
        (.image, Symbol(name: "photo.fill", color: .systemTeal)),
        (.movie, Symbol(name: "film.fill", color: .systemIndigo)),
        (.audio, Symbol(name: "music.note", color: .systemPink)),
        (.archive, Symbol(name: "archivebox.fill", color: .systemBrown)),
        (.diskImage, Symbol(name: "externaldrive.fill", color: .systemGray)),
        (.spreadsheet, Symbol(name: "tablecells.fill", color: .systemGreen)),
        (.delimitedText, Symbol(name: "tablecells.fill", color: .systemGreen)),
        (.presentation, Symbol(name: "rectangle.on.rectangle.angled.fill", color: .systemOrange)),
        (.font, Symbol(name: "textformat", color: .systemGray)),
        (.shellScript, Symbol(name: "terminal.fill", color: .systemGray)),
        (.sourceCode, Symbol(name: "chevron.left.forwardslash.chevron.right", color: .systemPurple)),
        (.html, Symbol(name: "globe", color: .systemBlue)),
        (.database, Symbol(name: "cylinder.split.1x2.fill", color: .systemGray)),
        (.x509Certificate, Symbol(name: "checkmark.seal.fill", color: .systemGreen)),
        (.json, Symbol(name: "curlybraces", color: .systemOrange)),
        (.xml, Symbol(name: "chevron.left.forwardslash.chevron.right", color: .systemOrange)),
        (.yaml, Symbol(name: "list.bullet.indent", color: .systemOrange)),
        (.text, Symbol(name: "doc.text.fill", color: .systemGray)),
    ]

    private static func symbol(forExtension name: String) -> Symbol {
        let plain = Symbol(name: "doc.fill", color: .systemGray)
        guard let type = UTType(filenameExtension: name), !type.isDynamic else {
            return TextFiles.isText(extension: name) ? Symbol(name: "doc.text.fill", color: .systemGray) : plain
        }
        return known.first { type.conforms(to: $0.0) }?.1 ?? plain
    }
}

extension FileItem {
    /// Like “Yesterday – 12 KB”.
    var summary: String {
        [modifiedText, sizeText].compactMap(\.self).joined(separator: " – ")
    }
}
