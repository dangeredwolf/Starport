#if MAC_APP_STORE
import AppKit

/// Rust opens paths asynchronously, sometimes before the first window is shown. Keep each restored
/// scope alive for as long as its owner can use it, including retries after a restart.
final class SandboxAccess {
    static var current: SandboxAccess?
    static let downloads = "downloads"
    static let sshFolder = "ssh-folder"
    static let keys = "keys"
    /// One for each, so that a folder can still be suggested after others were synchronized.
    static func sync(_ folder: URL) -> String { "sync-\(folder.path)" }
    static func transfer(_ id: UInt64, upload: Bool) -> String { "\(upload ? "upload" : "download")-\(id)" }

    static var usualSSHFolder: URL {
        let home = getpwuid(getuid()).map { String(cString: $0.pointee.pw_dir) } ?? NSHomeDirectory()
        return URL(filePath: home, directoryHint: .isDirectory).appending(path: ".ssh")
    }

    private(set) var sshConfig: String?
    private(set) var sshDirectory: URL?
    private var file: StoredFile
    private var bookmarks: [String: [String: Data]]
    private var active: [String: [URL]] = [:]

    init(folder: URL) {
        file = StoredFile(folder.appending(path: "File Access.json"))
        bookmarks = file.load([String: [String: Data]].self) ?? [:]
        var changed = false
        for (owner, entries) in bookmarks {
            for (path, data) in entries {
                do {
                    var stale = false
                    let url = try URL(
                        resolvingBookmarkData: data, options: [.withSecurityScope, .withoutUI, .withoutMounting],
                        relativeTo: nil, bookmarkDataIsStale: &stale)
                    // Never redirect a queued transfer to a different path.
                    guard url.path == path, url.startAccessingSecurityScopedResource() else { continue }
                    active[owner, default: []].append(url)
                    if stale {
                        bookmarks[owner]?[path] = try bookmark(url, for: owner)
                        changed = true
                    }
                } catch { NSLog("Cannot restore file access for %@: %@", owner, error.localizedDescription) }
            }
        }
        if changed { save() }
        configureSSH(active[Self.sshFolder]?.first)
    }

    func chooseSSHFolder(_ url: URL?) {
        // Include accepts globs and tokens. Never interpret a selected folder as a pattern.
        if let url, url.path.rangeOfCharacter(from: CharacterSet(charactersIn: "\n\r\"\\*?[]%$")) != nil {
            NSApp.presentError(CocoaError(.fileReadInvalidFileName))
            return
        }
        forget(Self.sshFolder)
        if let url { remember([url], for: Self.sshFolder) }
        configureSSH(url)
    }

    /// OpenSSH expands its default known_hosts path outside the container. Keep trust decisions
    /// local to Starport, even if the user grants read access to an existing SSH configuration.
    private func configureSSH(_ directory: URL?) {
        let config = file.url.deletingLastPathComponent().appending(path: "ssh_config")
        let hosts = URL.homeDirectory.appending(path: ".ssh/known_hosts")
        var lines = ["UserKnownHostsFile \"\(hosts.path)\""]
        if let directory {
            let source = directory.appending(path: "config")
            if FileManager.default.fileExists(atPath: source.path) {
                lines.append("Include \"\(source.path)\"")
            }
            lines.append("Host *")
            for name in ["id_ed25519", "id_ecdsa", "id_rsa", "id_mldsa44_ed25519", "id_mldsa87_p384"] {
                let key = directory.appending(path: name)
                if FileManager.default.fileExists(atPath: key.path) { lines.append("IdentityFile \"\(key.path)\"") }
            }
        }
        do {
            try FileManager.default.createDirectory(at: config.deletingLastPathComponent(), withIntermediateDirectories: true)
            try (lines.joined(separator: "\n") + "\n").write(to: config, atomically: true, encoding: .utf8)
            sshDirectory = directory
            sshConfig = config.path
        } catch { NSLog("Cannot prepare SSH configuration: %@", error.localizedDescription) }
    }

    private func bookmark(_ url: URL, for owner: String) throws -> Data {
        var options: URL.BookmarkCreationOptions = [.withSecurityScope]
        if owner == Self.keys || owner == Self.sshFolder || owner.hasPrefix("upload-") {
            options.insert(.securityScopeAllowOnlyReadAccess)
        }
        return try url.bookmarkData(options: options, includingResourceValuesForKeys: nil, relativeTo: nil)
    }

    func remember(_ urls: [URL], for owner: String) {
        var entries: [String: Data] = [:]
        for url in urls {
            if url.path.hasPrefix(NSHomeDirectory() + "/") || url.path.hasPrefix(URL.downloadsDirectory.path + "/")
                || url.path == URL.downloadsDirectory.path { continue }
            do {
                entries[url.path] = try bookmark(url, for: owner)
            } catch { NSLog("Cannot retain file access for %@: %@", owner, error.localizedDescription) }
        }
        if owner == Self.keys {
            bookmarks[owner, default: [:]].merge(entries) { _, new in new }
        } else {
            if bookmarks[owner] == nil && entries.isEmpty { return }
            if owner == Self.downloads {
                active.removeValue(forKey: owner)?.forEach { $0.stopAccessingSecurityScopedResource() }
            }
            bookmarks[owner] = entries.isEmpty ? nil : entries
        }
        save()
    }

    func retainKeys(_ paths: Set<String>) {
        guard let keys = bookmarks[Self.keys], !Set(keys.keys).isSubset(of: paths) else { return }
        bookmarks[Self.keys] = keys.filter { paths.contains($0.key) }
        active[Self.keys]?.removeAll { url in
            guard !paths.contains(url.path) else { return false }
            url.stopAccessingSecurityScopedResource()
            return true
        }
        save()
    }

    /// History may expire while the app is closed. Only prune after the queue has loaded successfully.
    func retainTransfers(_ ids: Set<UInt64>) {
        for owner in bookmarks.keys where owner.hasPrefix("upload-") || owner.hasPrefix("download-") {
            if let id = UInt64(owner.split(separator: "-").last ?? ""), !ids.contains(id) { forget(owner) }
        }
    }

    func finish(_ id: UInt64) {
        forget(Self.transfer(id, upload: true))
        forget(Self.transfer(id, upload: false))
    }

    func forget(_ owner: String) {
        active.removeValue(forKey: owner)?.forEach { $0.stopAccessingSecurityScopedResource() }
        if bookmarks.removeValue(forKey: owner) != nil { save() }
    }

    func close() {
        for urls in active.values { urls.forEach { $0.stopAccessingSecurityScopedResource() } }
        active.removeAll()
    }

    private func save() {
        do { try file.save(bookmarks) }
        catch { NSLog("Cannot save file permissions: %@", error.localizedDescription) }
    }
}
#endif
