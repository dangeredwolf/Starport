import FileProvider
import StarportCore
import UIKit

/// Offers servers to the Files app, once they were reached at least once. Before that, there would be
/// nobody to ask for a password.
final class FilesIntegration {
    private let app: AppContext
    private let observers = Observers()
    private var reached: ProvidedServers
    private var syncing: Task<Void, Never>?
    private var signals: [UUID: Task<Void, Never>] = [:]

    init(app: AppContext) {
        self.app = app
        reached = ProvidedServers(folder: app.folder)
        // Without a group, the extension would not find any servers.
        guard AppGroup.name != nil else { return }
        observers.observe(Connection.didChangeState) { [weak self] in
            guard let connection = $0.object as? Connection, connection.isEstablished else { return }
            self?.connected(connection)
        }
        observers.observe(ServerList.didChange, from: app.servers) { [weak self] _ in self?.sync() }
        observers.observe(Preferences.didChange) { [weak self] _ in self?.sync() }
        observers.observe(Connection.didChangeFolder) { [weak self] in
            guard let connection = $0.object as? Connection else { return }
            self?.announceChanges(on: connection.server.id)
        }
        // Something may have been waiting for that.
        observers.observe(.fileProviderPendingSetDidChange) { [weak self] _ in
            if self?.isWaiting == true { self?.sync() }
        }
        observers.observe(UIApplication.willEnterForegroundNotification) { [weak self] _ in
            if self?.isWaiting == true { self?.sync() }
        }
        sync()
    }

    static var isOn: Bool { Preferences.settings.showInFiles }

    /// Whether servers are offered, but iOS does not show them. New apps often start out that way, and
    /// only the user can change it.
    static func isTurnedOffByUser() async -> Bool {
        guard isOn, let domains = try? await NSFileProviderManager.domains() else { return false }
        return domains.contains { !$0.userEnabled }
    }

    private func connected(_ connection: Connection) {
        let id = connection.server.id
        guard app.servers[id] != nil else { return }
        if reached[id] == nil { reached[id] = connection.server }
        sync()
        guard let manager = NSFileProviderManager(for: Self.domain(connection.server)) else { return }
        // The password or key that was missing there may be known now.
        manager.signalErrorResolved(NSFileProviderError(.notAuthenticated)) { _ in }
        manager.signalErrorResolved(NSFileProviderError(.serverUnreachable)) { _ in }
    }

    // MARK: Domains

    private static func domain(_ server: SavedServer) -> NSFileProviderDomain {
        let domain = NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier(server.id.uuidString), displayName: server.title)
        // Deleting there means deleting on the server.
        if #available(iOS 18, *) { domain.supportsSyncingTrash = false }
        return domain
    }

    /// One after another, with the latest state in the end.
    private func sync() {
        let previous = syncing
        syncing = Task {
            await previous?.value
            do { try await update() } catch { NSLog("Cannot update the Files app: %@", "\(error)") }
        }
    }

    /// Whether a domain has to go, but there are changes in it that are not on the server yet.
    private var isWaiting = false

    /// The servers that the Files app should show, as of now.
    private func wantedServers() -> [SavedServer] {
        guard Self.isOn else { return [] }
        let known = app.servers.known
        // Nobody could confirm there that it is them. What it has downloaded would be there for everybody, too.
        return app.servers.servers.filter { reached[$0.id] != nil && !$0.serverAddress.needsPresence(known: known) }
    }

    /// Everything that did not work out in one update.
    private struct Failures: Error, CustomStringConvertible {
        var all: [(domain: String, error: any Error)] = []

        var description: String { all.map { "\($0.domain): \($0.error)" }.joined(separator: "; ") }
    }

    /// Goes on with the other domains if something is wrong with one of them.
    private func update() async throws {
        var failures = Failures()
        let wanted = wantedServers()
        // Of the domains that stay, even if only for now.
        var names: [String: String] = [:]
        isWaiting = false
        for domain in try await NSFileProviderManager.domains() {
            let id = domain.identifier.rawValue
            if Self.shouldKeep(domain, wanted: wanted, reached: reached) {
                names[id] = domain.displayName
                continue
            }
            // Who deletes a server was asked about this, unless that was on another device.
            let isDeleted = app.servers.removedHere.contains { $0.uuidString == id }
            if !isDeleted {
                guard await Self.isReadyToRemove(domain) else {
                    isWaiting = true
                    names[id] = domain.displayName
                    continue
                }
                // State may have changed while waiting for the system barrier.
                if Self.shouldKeep(domain, wanted: wantedServers(), reached: reached) {
                    names[id] = domain.displayName
                    continue
                }
            }
            do {
                try await NSFileProviderManager.remove(domain)
            } catch {
                failures.all.append((id, error))
                names[id] = domain.displayName
            }
        }
        let latestServers = app.servers.servers
        let latestWanted = wantedServers()
        // The extension needs to know the server for as long as there is a domain.
        for id in reached.servers.keys
        where names[id.uuidString] == nil && !latestServers.contains(where: { $0.id == id }) { reached[id] = nil }
        for server in latestWanted where names[server.id.uuidString] != server.title {
            // What is still to be uploaded from a domain has to go to the old address, so that may only
            // change once the domain is gone. It may also have been edited since the domain was looked at.
            if names[server.id.uuidString] != nil, !Self.isSamePlace(server, reached: reached) { continue }
            // The extension looks at this as soon as there is a domain.
            reached[server.id] = server
            do {
                try await NSFileProviderManager.add(Self.domain(server))
            } catch {
                failures.all.append((server.id.uuidString, error))
            }
        }
        if !failures.all.isEmpty { throw failures }
    }

    private static func shouldKeep(
        _ domain: NSFileProviderDomain, wanted: [SavedServer], reached: ProvidedServers
    ) -> Bool {
        let id = domain.identifier.rawValue
        guard let server = wanted.first(where: { $0.id.uuidString == id }) else { return false }
        // Its files would be taken for changed ones of the old server.
        return isSamePlace(server, reached: reached)
    }

    /// Whether a server still leads to where its domain was made for.
    private static func isSamePlace(_ server: SavedServer, reached: ProvidedServers) -> Bool {
        guard let known = reached[server.id] else { return false }
        return known.isSameConnection(as: server) && known.folder == server.folder
    }

    enum OutstandingWork: Equatable {
        case none
        /// Known pending filenames; `hasMore` is true when the system capped the pending set.
        case files([String], hasMore: Bool)
        /// Active uploads, unacknowledged disk changes, or an error preventing verification.
        case unverified
    }

    /// What is still unsynced or in flight in the Files app for `server`.
    static func outstandingWork(for server: SavedServer) async -> OutstandingWork {
        let domains: [NSFileProviderDomain]
        do {
            domains = try await NSFileProviderManager.domains()
        } catch {
            return isOn ? .unverified : .none
        }
        guard let domain = domains.first(where: { $0.identifier.rawValue == server.id.uuidString }) else {
            return .none
        }
        guard let manager = NSFileProviderManager(for: domain) else { return .unverified }
        switch await pending(in: manager) {
        case .failure:
            return .unverified
        case .success(let result) where !result.names.isEmpty || result.hasMore:
            return result.names.isEmpty ? .unverified : .files(result.names, hasMore: result.hasMore)
        case .success:
            break
        }
        if !manager.globalProgress(for: .uploading).isFinished { return .unverified }
        // Pending set can omit initial uploads and recent edits; probe the system barrier briefly.
        if await hasUnacknowledgedChanges(in: manager, timeout: .milliseconds(500)) {
            return .unverified
        }
        switch await pending(in: manager) {
        case .success(let after) where after.names.isEmpty && !after.hasMore:
            return .none
        case .success(let after):
            return after.names.isEmpty ? .unverified : .files(after.names, hasMore: after.hasMore)
        case .failure:
            return .unverified
        }
    }

    /// Waits for all disk changes below root to be acknowledged by the extension and verifies the
    /// pending set is empty without overflow or errors. Defers removal on any error.
    private static func isReadyToRemove(_ domain: NSFileProviderDomain) async -> Bool {
        guard let manager = NSFileProviderManager(for: domain) else { return false }
        guard case .success(let before) = await pending(in: manager), before.names.isEmpty, !before.hasMore
        else { return false }
        do {
            try await manager.waitForChanges(below: .rootContainer)
        } catch {
            return false
        }
        guard case .success(let after) = await pending(in: manager), after.names.isEmpty, !after.hasMore
        else { return false }
        return true
    }

    private static func hasUnacknowledgedChanges(
        in manager: NSFileProviderManager, timeout: Duration
    ) async -> Bool {
        await withCheckedContinuation { continuation in
            var isDone = false
            var timer: Task<Void, Never>?
            let finish: @MainActor (Bool) -> Void = { hasWork in
                guard !isDone else { return }
                isDone = true
                timer?.cancel()
                continuation.resume(returning: hasWork)
            }
            timer = Task {
                try? await Task.sleep(for: timeout)
                finish(true)
            }
            manager.waitForChanges(below: .rootContainer) { error in
                Task { @MainActor in finish(error != nil) }
            }
        }
    }

    private static func pending(
        in manager: NSFileProviderManager
    ) async -> Result<(names: [String], hasMore: Bool), any Error> {
        await withCheckedContinuation { continuation in
            let enumerator = manager.enumeratorForPendingItems()
            let observer = PendingItems(enumerator: enumerator) { continuation.resume(returning: $0) }
            enumerator.enumerateItems(for: observer, startingAt: NSFileProviderPage(Data()))
        }
    }

    /// The app has changed something, so that the Files app does not have to find out by itself.
    private func announceChanges(on id: UUID) {
        guard Self.isOn, let server = reached[id] else { return }
        signals[id]?.cancel()
        signals[id] = Task {
            // Changes mostly come in groups. The extension relies on this pause as well.
            try? await Task.sleep(for: .seconds(1.1))
            guard !Task.isCancelled else { return }
            try? await NSFileProviderManager(for: Self.domain(server))?.signalEnumerator(for: .workingSet)
        }
    }
}

/// Collects what is still pending sync, including renames/deletes and whether the set overflowed.
private nonisolated final class PendingItems: NSObject, NSFileProviderEnumerationObserver {
    /// Has to stay around until it is done.
    private var enumerator: (any NSFileProviderPendingSetEnumerator)?
    private var names: [String] = []
    private let onEnd: (Result<(names: [String], hasMore: Bool), any Error>) -> Void

    init(
        enumerator: any NSFileProviderPendingSetEnumerator,
        onEnd: @escaping (Result<(names: [String], hasMore: Bool), any Error>) -> Void
    ) {
        self.enumerator = enumerator
        self.onEnd = onEnd
    }

    func didEnumerate(_ items: [any NSFileProviderItem]) {
        names += items.map(\.filename)
    }

    func finishEnumerating(upTo page: NSFileProviderPage?) {
        if let page { return enumerator?.enumerateItems(for: self, startingAt: page) ?? () }
        let hasMore = enumerator?.isMaximumSizeReached ?? false
        end(.success((names, hasMore)))
    }

    func finishEnumeratingWithError(_ error: any Error) { end(.failure(error)) }

    private func end(_ result: Result<(names: [String], hasMore: Bool), any Error>) {
        enumerator = nil
        onEnd(result)
    }
}
