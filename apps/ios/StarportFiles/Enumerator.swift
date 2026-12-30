import FileProvider
import StarportCore

/// Lists a folder, or reports what has changed anywhere.
nonisolated final class Enumerator: NSObject, NSFileProviderEnumerator, Sendable {
    enum Subject: Sendable {
        /// The working set: everything that the system has seen.
        case everything
        case item(Int64)
    }

    private let subject: Subject
    private let server: ProvidedServer
    /// While this exists, somebody is looking at the folder. Servers do not say when something
    /// changes, so that is the time to ask.
    private let watch: Task<Void, Never>?

    init(of subject: Subject, on server: ProvidedServer) {
        self.subject = subject
        self.server = server
        watch = if case .item(let id) = subject { Task { @MainActor in await Self.watch(id, on: server) } } else { nil }
    }

    func invalidate() { watch?.cancel() }

    @MainActor
    private static func watch(_ id: Int64, on server: ProvidedServer) async {
        var pause = Duration.seconds(20)
        while true {
            try? await Task.sleep(for: pause)
            guard !Task.isCancelled else { return }
            do {
                let item = try server.mirror.item(id: id)
                if try await server.refresh(item.isFolder ? item.id : item.parent) { server.announce() }
                pause = .seconds(20)
            } catch {
                pause = min(pause * 2, .seconds(300))
            }
        }
    }

    // MARK: What there is

    func enumerateItems(for observer: any NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        nonisolated(unsafe) let observer = observer
        let size = UInt32(max(observer.suggestedPageSize ?? 0, 200))
        // Pages are ours to define. The first has one of two names that the system gives it.
        let after = Self.position(of: page)
        Task { @MainActor in
            do {
                let result = try await pageItems(after: after, limit: size)
                observer.didEnumerate(result.items.map(server.provide))
                let next = result.hasMore ? result.items.last.map { Self.page(after: $0.id) } : nil
                observer.finishEnumerating(upTo: next)
            } catch {
                observer.finishEnumeratingWithError(server.explain(error))
            }
        }
    }

    private static let mark = Data("after ".utf8)

    private static func page(after id: Int64) -> NSFileProviderPage {
        NSFileProviderPage(mark + Data(String(id).utf8))
    }

    private static func position(of page: NSFileProviderPage) -> Int64? {
        guard page.rawValue.starts(with: mark) else { return nil }
        return Int64(String(decoding: page.rawValue.dropFirst(mark.count), as: UTF8.self))
    }

    @MainActor
    private func pageItems(after: Int64?, limit: UInt32) async throws -> MirrorPage {
        guard case .item(let id) = subject else {
            return try server.mirror.everythingPage(after: after, limit: limit)
        }
        let item = try server.mirror.item(id: id)
        guard item.isFolder else {
            return MirrorPage(items: after == nil ? [item] : [], hasMore: false)
        }
        if after == nil {
            do {
                if try await server.refresh(id) { server.announce() }
            } catch let error as StarportError where error.isTransient {
                // Better what was there last time than nothing.
                guard let known = try server.mirror.childrenPage(folder: id, after: nil, limit: limit) else {
                    throw error
                }
                return known
            }
        }
        return try server.mirror.childrenPage(folder: id, after: after, limit: limit)
            ?? MirrorPage(items: [], hasMore: false)
    }

    // MARK: What has changed

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        nonisolated(unsafe) let done = completionHandler
        Task { @MainActor in done(try? Self.anchor(server.mirror.anchor())) }
    }

    func enumerateChanges(for observer: any NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        nonisolated(unsafe) let observer = observer
        Task { @MainActor in
            do {
                var refreshError: (any Error)?
                do { try await server.refreshKnown() }
                catch { refreshError = error }
                guard let since = Int64(String(decoding: anchor.rawValue, as: UTF8.self)),
                    let changes = try server.mirror.changes(since: since)
                else { throw NSFileProviderError(.syncAnchorExpired) }
                // Changes already recorded are still deliverable if a later listing failed.
                let count = changes.updated.count + changes.gone.count
                if count == 0, let refreshError, (refreshError as? StarportError)?.isTransient != true {
                    throw refreshError
                }
                // Changes may share one revision, so there is no safe intermediate anchor.
                if let size = observer.suggestedBatchSize, size > 0, size < (count + 99) / 100 {
                    throw NSFileProviderError(.syncAnchorExpired)
                }
                observer.didUpdate(changes.updated.map(server.provide))
                observer.didDeleteItems(withIdentifiers: changes.gone.map(ProvidedItem.identifier))
                observer.finishEnumeratingChanges(upTo: Self.anchor(changes.anchor), moreComing: false)
            } catch {
                observer.finishEnumeratingWithError(server.explain(error))
            }
        }
    }

    private static func anchor(_ value: Int64) -> NSFileProviderSyncAnchor {
        NSFileProviderSyncAnchor(Data(String(value).utf8))
    }
}
