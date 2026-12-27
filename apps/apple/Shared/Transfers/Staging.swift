import Foundation
import UniformTypeIdentifiers
import os

/// A folder for files that are on their way from or to a server. Goes away together with this.
nonisolated final class Staging: Sendable {
    let folder: URL

    /// On a Mac, other apps use the same place for what is temporary.
    private static let all = FileManager.default.temporaryDirectory
        .appending(path: "\(Bundle.main.bundleIdentifier ?? "Starport") Staging")
    /// For files that transfers need, which may be much later. The system must not clean up there.
    static var home: URL { kept.withLock { $0 } ?? all }
    private static let kept = OSAllocatedUnfairLock<URL?>(initialState: nil)

    private let stays: OSAllocatedUnfairLock<Bool>

    /// If it is to be `lasting`, it stays until the app is started again.
    init(lasting: Bool = false, forTransfer: Bool = false) throws {
        stays = OSAllocatedUnfairLock(initialState: lasting)
        folder = (forTransfer ? Self.home : Self.all).appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    }

    deinit { if !stays.withLock({ $0 }) { remove() } }

    /// Somebody else is going to remove it.
    func handOver() { stays.withLock { $0 = true } }

    /// Says where files for transfers are kept. Call before there are any.
    static func keep(in folder: URL) {
        var home = folder.appending(path: "Staging")
        try? FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        // They are copies, and too large for that.
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? home.setResourceValues(values)
        kept.withLock { [home] in $0 = home }
    }

    /// Removes files for transfers that nobody needs any more. Call before making any.
    static func removeAbandoned(needed: @escaping @Sendable () async -> [String]?) {
        let found = (try? FileManager.default.contentsOfDirectory(at: home, includingPropertiesForKeys: nil)) ?? []
        guard home != all, !found.isEmpty else { return }
        Task.detached(priority: .background) {
            guard let paths = await needed() else { return }
            let needed = Set(paths.map { URL(filePath: $0).lastPathComponent })
            for folder in found where !needed.contains(folder.lastPathComponent) {
                try? FileManager.default.removeItem(at: folder)
            }
        }
    }

    func remove() { try? FileManager.default.removeItem(at: folder) }

    /// What was left when the app was last ended. Call before making any.
    static func removeLeftovers() {
        let old = FileManager.default.temporaryDirectory.appending(path: "Leftovers \(UUID().uuidString)")
        if rename(all.path, old.path) == 0 {
            Task.detached(priority: .background) { try? FileManager.default.removeItem(at: old) }
        }
        #if os(macOS) && !MAC_APP_STORE
        // Clean abandoned Share extension attachments without disturbing a handoff in progress.
        let roots = shareStagingRoots
        Task.detached(priority: .background) {
            for root in roots { removeOld(in: root, olderThan: 24 * 60 * 60) }
        }
        #endif
    }

    static func removeOldLeftovers(olderThan age: TimeInterval) {
        removeOld(in: all, olderThan: age)
    }

    private static func removeOld(in root: URL, olderThan age: TimeInterval) {
        let cutoff = Date.now.addingTimeInterval(-age)
        let keys: [URLResourceKey] = [.contentModificationDateKey, .creationDateKey]
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: root, includingPropertiesForKeys: keys, options: []
        ) else { return }
        for entry in entries {
            let values = try? entry.resourceValues(forKeys: Set(keys))
            let stamp = values?.contentModificationDate ?? values?.creationDate
            if let stamp, stamp < cutoff {
                try? FileManager.default.removeItem(at: entry)
            }
        }
    }

    #if os(macOS)
    static var shareStagingRoots: [URL] {
        let shareID = "\(Bundle.main.bundleIdentifier ?? "Starport").share"
        #if MAC_APP_STORE
        let home = getpwuid(getuid()).map { URL(filePath: String(cString: $0.pointee.pw_dir)) } ?? .homeDirectory
        #else
        let home = FileManager.default.homeDirectoryForCurrentUser
        #endif
        let container = home
            .appending(path: "Library/Containers/\(shareID)/Data/tmp/\(shareID) Staging")
        let sharedTemp = FileManager.default.temporaryDirectory.appending(path: "\(shareID) Staging")
        return [container, sharedTemp]
    }

    /// Moves any files staged by the Share extension into a local `Staging` owned by the main app,
    /// so they stay alive while the offer or a retryable transfer needs them and are cleaned up after.
    static func claimShared(
        _ files: [URL], from roots: [URL] = shareStagingRoots
    ) -> (files: [URL], baggage: Staging?) {
        let prefixes = roots.map { $0.resolvingSymlinksInPath().standardizedFileURL.path + "/" }
        var staging: Staging?
        var claimed: [URL] = []
        for url in files {
            let resolved = url.resolvingSymlinksInPath().standardizedFileURL
            guard let prefix = prefixes.first(where: { resolved.path.hasPrefix($0) }) else {
                claimed.append(url)
                continue
            }
            do {
                let targetStaging = try staging ?? {
                    let created = try Staging(forTransfer: true)
                    staging = created
                    return created
                }()
                let target = try targetStaging.place(for: url.lastPathComponent)
                #if MAC_APP_STORE
                // Launch Services grants the attachment, not its parent. The extension cleans up its originals.
                try FileManager.default.copyItem(at: resolved, to: target)
                #else
                try FileManager.default.moveItem(at: resolved, to: target)
                // Remove empty per-file / per-staging wrapper directories left in the extension's container.
                let root = URL(filePath: String(prefix.dropLast()))
                var directory = resolved.deletingLastPathComponent()
                while directory.path.hasPrefix(prefix), directory != root {
                    let contents = (try? FileManager.default.contentsOfDirectory(atPath: directory.path)) ?? []
                    guard contents.isEmpty else { break }
                    try? FileManager.default.removeItem(at: directory)
                    directory = directory.deletingLastPathComponent()
                }
                #endif
                claimed.append(target)
            } catch {
                claimed.append(url)
            }
        }
        return (claimed, staging)
    }
    #endif

    /// Every file gets a folder of its own, as names may repeat.
    private func place(for name: String) throws -> URL {
        let own = folder.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: own, withIntermediateDirectories: true)
        return own.appending(path: name)
    }

    // MARK: Taking files in

    /// Copies something that the user picked, which may first have to come out of a cloud. On the same
    /// disk, a copy takes neither time nor space.
    @concurrent
    func take(_ file: URL, name: String? = nil) async throws -> URL {
        let isOutside = file.startAccessingSecurityScopedResource()
        defer { if isOutside { file.stopAccessingSecurityScopedResource() } }
        let target = try place(for: name ?? file.lastPathComponent)
        var failure: NSError?
        var result = Result<Void, any Error>.success(())
        NSFileCoordinator().coordinate(readingItemAt: file, options: .withoutChanges, error: &failure) { source in
            result = Result { try FileManager.default.copyItem(at: source, to: target) }
        }
        if let failure { throw failure }
        try result.get()
        return target
    }

    @concurrent
    func take(_ data: Data, name: String) async throws -> URL {
        let target = try place(for: name)
        try data.write(to: target)
        return target
    }

    /// Takes something that was dropped or shared, or picked from the photo library.
    func take(_ provider: NSItemProvider) async throws -> URL {
        let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
        // The first is the one that the other app thinks is best.
        guard let type = types.first(where: { $0.conforms(to: .data) || $0.conforms(to: .directory) }) else {
            throw CocoaError(.fileReadUnsupportedScheme)
        }
        let name = provider.suggestedName
        let loading = OSAllocatedUnfairLock<Progress?>(uncheckedState: nil)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let progress = provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { file, error in
                    continuation.resume(
                        with: Result {
                            guard let file else { throw error ?? CocoaError(.fileReadUnknown) }
                            let target = try self.place(for: Self.name(of: file, suggested: name, type: type))
                            // Gone as soon as this returns.
                            try FileManager.default.copyItem(at: file, to: target)
                            return target
                        })
                }
                loading.withLockUnchecked { $0 = progress }
            }
        } onCancel: {
            loading.withLockUnchecked { $0?.cancel() }
        }
    }

    /// Some apps say what a file is called, but give it another name.
    static func name(of file: URL, suggested: String?, type: UTType? = nil) -> String {
        var file = file
        // Pictures that never were a file may come without an ending. Real files are meant to be like that.
        if file.pathExtension.isEmpty, let type, type.conforms(to: .image) || type.conforms(to: .audiovisualContent),
            let end = type.preferredFilenameExtension
        {
            file.appendPathExtension(end)
        }
        let actual = file.lastPathComponent
        guard let suggested = suggested?.replacingOccurrences(of: "/", with: ":"), !suggested.isEmpty,
            !suggested.hasPrefix(".")
        else { return actual }
        let end = file.pathExtension
        let hasEnd = end.isEmpty || (suggested as NSString).pathExtension.lowercased() == end.lowercased()
        return hasEnd ? suggested : "\(suggested).\(end)"
    }
}
