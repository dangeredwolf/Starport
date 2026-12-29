import Foundation
import StarportCore

/// What is part of many texts. All others are in the code, right where they are used, and in the string catalogs.
nonisolated enum Words {
    /// A name in the quotation marks of the user's language.
    static func quoted(_ name: String) -> String {
        String(localized: "“\(name)”", comment: "The name of a file, folder or server in quotation marks")
    }

    /// Part of texts such as “Downloading 3 items”.
    static func items(_ count: Int) -> String {
        String(localized: "\(count) items", comment: "Files and folders. Part of texts such as “Downloading 3 items”")
    }

    static func files(_ count: UInt64) -> String {
        String(localized: "\(Int(clamping: count)) files")
    }

    static func folders(_ count: UInt64) -> String {
        String(localized: "\(Int(clamping: count)) folders")
    }

    /// While adding up how large a folder is.
    static func notOpened(_ folders: UInt64) -> String {
        String(localized: "\(Int(clamping: folders)) folders couldn't be opened and are not included.")
    }

    static func withoutSize(_ files: UInt64) -> String {
        String(localized: "The server doesn't say how large \(Int(clamping: files)) files are.")
    }

    static func results(_ count: Int) -> String {
        String(localized: "\(count) results", comment: "How much a search has found")
    }

    /// A search gives up when there is more than anybody wants to see.
    static func firstResults(_ count: Int) -> String {
        String(localized: "The first \(count) results", comment: "A search has found more than that")
    }

    static func notSearched(_ folders: Int) -> String {
        String(localized: "\(folders) folders couldn't be searched")
    }

    /// What something is about: the name if there is only one, and otherwise how many there are.
    static func nameOrCount<S: Sequence<String>>(_ names: S) -> String {
        let names = Array(names)
        return names.count == 1 ? quoted(names[0]) : items(names.count)
    }

    /// Short facts in a row, such as “3 files – 2 skipped”.
    static func row(_ facts: String...) -> String {
        facts.filter { !$0.isEmpty }.joined(separator: " – ")
    }

    static func bytes(_ count: UInt64) -> String {
        Int64(clamping: count).formatted(.byteCount(style: .file, spellsOutZero: false))
    }

    /// How much of something there is so far.
    static func bytes(_ done: UInt64, of all: UInt64) -> String {
        String(localized: "\(bytes(done)) of \(bytes(all))", comment: "Such as “2 MB of 5 MB”")
    }

    /// The first of several problems, and that there are others.
    static func problems(_ first: String, count: Int) -> String {
        guard count > 1 else { return first }
        let others = String(localized: "(and \(count - 1) more problems)", comment: "Follows the first problem")
        return "\(first) \(others)"
    }

    /// Messages of the core begin in lower case, for use within a sentence.
    static func sentence(_ text: String) -> String { text.prefix(1).localizedUppercase + text.dropFirst() }
}

/// Lets the core speak the language that the system chose for us. Each process has to do this first.
nonisolated func chooseLanguage() {
    _ = setLanguages(wanted: Bundle.main.preferredLocalizations)
}
