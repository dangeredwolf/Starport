import Foundation
import UniformTypeIdentifiers

/// What can be told about whether a file is text.
nonisolated enum TextFiles {
    /// By looking inside.
    @concurrent
    static func looksLikeText(_ file: URL) async -> Bool {
        guard let handle = try? FileHandle(forReadingFrom: file) else { return false }
        defer { try? handle.close() }
        let start = (try? handle.read(upToCount: 8192)) ?? Data()
        // Whatever the encoding, text has no control characters but these.
        return start.allSatisfy { $0 >= 0x20 || (0x08...0x0d).contains($0) || $0 == 0x1b }
    }

    /// Common on servers, but nothing that Apple's systems have a name for.
    private static let extensions: Set<String> = [
        "cfg", "cnf", "conf", "config", "crontab", "env", "htaccess", "ini", "lock", "properties", "service", "sql",
        "timer", "toml", "tf", "vue",
    ]

    /// By the name alone.
    static func isText(extension name: String) -> Bool {
        extensions.contains(name) || UTType(filenameExtension: name)?.conforms(to: .text) == true
    }
}
