import Foundation
import StarportCore

/// Finds out what is new in the list of servers, and puts what other devices have changed into it. Knows
/// nothing about how that gets from one to the other, see `CloudSync`.
final class ServerSync {
    /// What is in iCloud about a server, as far as we know.
    nonisolated struct Entry: Codable, Sendable {
        /// Its identity on this device. Usually the same, unless it was in the list before there was any syncing.
        let local: UUID
        /// What iCloud had the last time. Whatever is different in the list was changed here.
        var known: SyncedServer?
        /// Where it is in the list, see `SyncedServer`.
        var position: Double?
        /// What iCloud needs to notice that somebody else was faster.
        var record: Data?
        /// The user has removed it here, but iCloud does not know yet.
        var isRemoved = false
        /// It is from a newer version of the app, so this one must not change it.
        var isUnreadable = false
    }

    nonisolated struct State: Codable, Sendable {
        var entries: [UUID: Entry] = [:]
        /// Whether we have seen all there is in iCloud. Before that, nothing may be sent, or servers that are on
        /// both would be there twice.
        var isMerged = false
        /// Something is from a newer version of the app, so everything has to be looked at again the next time.
        var isIncomplete = false
        /// Everything is about to be looked at again. Until that is done, nothing may be sent, as what we have
        /// may lack something that iCloud has.
        var refetch: Refetch?
        /// What the version of the app that has got all of this knew about servers. Older ones do not say.
        var format: Int? = State.latestFormat
        /// Whose iCloud it is.
        var account: String?
        /// Where `CloudSync` has left off.
        var engine: Data?
        /// A full fetch only delivers records that still exist. If interrupted, replay
        /// changes from the last incremental fetch first to pick up any deletions.
        var beforeRefetch: Data?

        /// To be raised with everything new that is saved about a server. Older versions have left that out of
        /// what they have got, and iCloud does not send it again on its own.
        static let latestFormat = 1
    }

    nonisolated enum Refetch: String, Codable, Sendable {
        /// First comes what is new since the last time, as only that says what was removed.
        case due
        /// From the beginning. If that is interrupted, it has to start over.
        case running
    }

    /// Something that was added or changed elsewhere.
    nonisolated struct Change: Sendable {
        let id: UUID
        let content: Data?
        let record: Data
    }

    private(set) var state: State
    private let list: ServerList
    private var file: StoredFile
    /// Those that were in the list the last time. What has disappeared since was removed by the user. Without
    /// that, it could also be that the list was damaged, and that is no reason to remove it everywhere.
    private var seen: Set<UUID> = []
    /// The list tells everybody about what we do to it, which includes us.
    private var isApplying = false
    /// The list could not be saved. Until that works, nothing goes in either direction, or what is missing in it
    /// would look like the user has removed it. Whatever was received since has to come again.
    private(set) var needsSaving = false

    enum Environment {
        case development, production

        // Keep existing release users' change tokens and pending uploads.
        var filename: String { self == .development ? "Sync-Development.json" : "Sync.json" }
    }

    init(list: ServerList, folder: URL, environment: Environment = .production) {
        self.list = list
        file = StoredFile(folder.appending(path: environment.filename))
        state = file.load(State.self) ?? State()
    }

    func change(_ change: (inout State) -> Void) {
        change(&state)
        do { try file.save(state) } catch { NSLog("Cannot save %@: %@", file.url.path, "\(error)") }
    }

    /// Before anything else. Brings back servers that got lost while we were not looking.
    func start() {
        if state.isIncomplete || state.format != State.latestFormat || state.refetch == .running {
            change {
                $0.format = State.latestFormat
                $0.isIncomplete = false
                if $0.refetch == .running, let previous = $0.beforeRefetch {
                    $0.engine = previous
                    $0.beforeRefetch = nil
                    $0.refetch = .due
                } else if $0.engine == nil || $0.refetch == .running {
                    $0.refetch = .running
                    $0.engine = nil
                } else {
                    $0.refetch = .due
                }
            }
        }
        if needsSaving {
            do {
                try list.replace(list.servers, pins: [:])
                needsSaving = false
            } catch {
                NSLog("Still cannot save the list of servers: %@", "\(error)")
            }
        }
        let lost = state.entries.filter { !$1.isRemoved && list[$1.local] == nil }
        if !lost.isEmpty {
            var arrivals = Arrivals(state, list)
            arrivals.settle()
            for (id, entry) in lost {
                if let known = entry.known {
                    arrivals.put(known, id: id, entry: entry)
                } else {
                    arrivals.state.entries[id] = nil
                }
            }
            apply(arrivals)
        }
        seen = Set(list.servers.map(\.id))
    }

    /// We have got all that is new. Returns whether everything has to be fetched from the beginning now.
    func fetched() -> Bool {
        guard !needsSaving, let refetch = state.refetch else { return false }
        change {
            $0.refetch = refetch == .due ? .running : nil
            $0.beforeRefetch = refetch == .due ? $0.engine : nil
            if refetch == .due { $0.engine = nil }
        }
        return refetch == .due
    }

    /// Starts from the beginning, without touching the list. `account` stays.
    func forget() {
        change { $0 = State(account: $0.account) }
    }

    // MARK: From here

    /// What iCloud does not have yet, or not any more.
    func pending() -> (saves: Set<UUID>, removals: Set<UUID>) {
        guard !isApplying else { return ([], []) }
        let ids = Set(list.servers.map(\.id))
        let removed = seen.subtracting(ids)
        seen = ids
        var next = state
        for (id, entry) in next.entries where removed.contains(entry.local) { next.entries[id]?.isRemoved = true }
        guard state.isMerged, state.refetch == nil, !needsSaving else {
            // Nobody could tell later on.
            if !removed.isEmpty { change { $0 = next } }
            return ([], [])
        }
        let known = Set(next.entries.values.lazy.filter { !$0.isRemoved }.map(\.local))
        for id in ids.subtracting(known) {
            // Somebody may have removed it and then saved it again.
            next.entries[next.entries[id] == nil ? id : UUID()] = Entry(local: id)
        }
        var arrivals = Arrivals(next, list)
        let wasMoved = arrivals.settle()
        if wasMoved || next.entries.count != state.entries.count || !removed.isEmpty {
            change { $0 = arrivals.state }
        }
        return (
            saves: Set(state.entries.filter { $1.isWritable && current($0) != $1.known }.keys),
            removals: Set(state.entries.filter(\.value.isRemoved).keys)
        )
    }

    /// The server as it is now, to be sent. Nothing if it is gone, or has to wait.
    func content(_ id: UUID) -> Data? {
        guard state.refetch == nil, state.entries[id]?.isWritable == true else { return nil }
        return current(id).flatMap { try? JSONEncoder().encode($0) }
    }

    private func current(_ id: UUID) -> SyncedServer? { Arrivals(state, list).current(id) }

    /// iCloud has it now.
    func sent(_ id: UUID, content: Data?, record: Data) {
        change {
            $0.entries[id]?.known = content.flatMap(SyncedServer.init(content:))
            $0.entries[id]?.record = record
        }
    }

    /// iCloud has never heard of it, or not any more.
    func isUnknown(_ id: UUID) {
        change {
            $0.entries[id]?.known = nil
            $0.entries[id]?.record = nil
        }
    }

    /// iCloud has removed it because we wanted that.
    func removed(_ id: UUID) {
        guard state.entries[id]?.isRemoved == true else { return }
        change { $0.entries[id] = nil }
    }

    // MARK: From elsewhere

    /// What was changed or removed by other devices.
    func receive(_ changes: [Change], removed: [UUID] = []) {
        guard !needsSaving else { return }
        var arrivals = Arrivals(state, list)
        arrivals.settle()
        var contents: [(change: Change, server: SyncedServer)] = []
        for change in changes {
            if let server = change.content.flatMap(SyncedServer.init(content:)) {
                contents.append((change, server))
            } else {
                NSLog("Cannot make sense of server %@ in iCloud", change.id.uuidString)
                arrivals.state.entries[change.id]?.isUnreadable = true
                arrivals.state.isIncomplete = true
            }
        }
        // Those that others lead through come first, or else the others would not be recognized.
        var waiting = Set(contents.map(\.change.id))
        while !contents.isEmpty {
            let next = contents.firstIndex { content in
                content.server.server.through?.contains { $0.server.map(waiting.contains) ?? false } != true
            }
            // If they lead through each other, none of them works anyway.
            let (change, theirs) = contents.remove(at: next ?? 0)
            waiting.remove(change.id)
            arrivals.receive(theirs, id: change.id, record: change.record)
        }
        for id in removed { arrivals.remove(id) }
        apply(arrivals)
    }

    private func apply(_ arrivals: Arrivals) {
        var arrivals = arrivals
        arrivals.arrange()
        isApplying = true
        defer { isApplying = false }
        do {
            if arrivals.hasChanges {
                // There may be something that nobody has told us about yet.
                let removed = seen.subtracting(list.servers.map(\.id))
                try list.replace(arrivals.servers, pins: arrivals.pins)
                seen = removed.union(list.servers.map(\.id))
            }
            change { $0 = arrivals.state }
        } catch {
            NSLog("Cannot save what is new in iCloud: %@", "\(error)")
            needsSaving = true
        }
    }
}

nonisolated private extension ServerSync.Entry {
    var isWritable: Bool { !isRemoved && !isUnreadable }
}

nonisolated private extension SyncedServer {
    init?(content: Data) {
        guard let server = try? JSONDecoder().decode(Self.self, from: content),
            (server.format ?? 0) <= ServerSync.State.latestFormat
        else { return nil }
        self = server
    }
}

/// The list as it will be, and what we will know about it.
private struct Arrivals {
    var state: ServerSync.State
    private(set) var servers: [SavedServer]
    /// Only of those that may have others now.
    private(set) var pins: [UUID: [RemotePath]] = [:]
    private(set) var hasChanges = false
    private let list: ServerList

    init(_ state: ServerSync.State, _ list: ServerList) {
        self.state = state
        self.list = list
        servers = list.servers
    }

    // MARK: Identities

    private func index(_ local: UUID) -> Int? { servers.firstIndex { $0.id == local } }

    /// What a server is called in iCloud. Those that nobody knows stay as they are.
    private func shared(_ local: UUID) -> UUID {
        state.entries.first { !$1.isRemoved && $1.local == local }?.key ?? local
    }

    private func translated(_ server: SavedServer, id: UUID, _ translate: (UUID) -> UUID) -> SavedServer {
        var server = server
        server.id = id
        server.through = server.through?.map {
            var jump = $0
            jump.server = jump.server.map(translate)
            return jump
        }
        return server
    }

    private func local(_ server: SavedServer, id: UUID) -> SavedServer {
        translated(server, id: id) { state.entries[$0]?.local ?? $0 }
    }

    /// The server as others should see it.
    func current(_ id: UUID) -> SyncedServer? {
        guard let entry = state.entries[id], let index = index(entry.local) else { return nil }
        return SyncedServer(
            server: translated(servers[index].withoutKeys, id: id, shared),
            pins: (pins[entry.local] ?? list.pinned(on: entry.local)).map(\.bytes), position: entry.position)
    }

    // MARK: Order

    private struct Place {
        let id: UUID
        var position: Double?

        func isAbove(_ other: Place) -> Bool {
            guard let position, let theirs = other.position else { return false }
            return position == theirs ? id.uuidString < other.id.uuidString : position < theirs
        }
    }

    /// Those that iCloud knows or is about to, from top to bottom.
    private var places: [Place] {
        let ids = Dictionary(
            state.entries.lazy.filter { !$1.isRemoved }.map { ($1.local, $0) }, uniquingKeysWith: { one, _ in one })
        return servers.compactMap { ids[$0.id] }.map { Place(id: $0, position: state.entries[$0]?.position) }
    }

    /// Gives new positions to servers that were added or moved here, and to as few others as possible. Returns
    /// whether there were any.
    @discardableResult
    mutating func settle() -> Bool {
        var places = places
        if zip(places, places.dropFirst()).allSatisfy({ $0.isAbove($1) }), places.first?.position != nil || places.isEmpty {
            return false
        }
        let kept = Self.inOrder(places)
        var start = 0
        for end in kept + [places.count] {
            let count = Double(end - start)
            let above = start > 0 ? places[start - 1].position : nil
            let below = end < places.count ? places[end].position : nil
            for index in start..<max(start, end) {
                let step = Double(index - start + 1)
                places[index].position = switch (above, below) {
                case (let above?, let below?): above + (below - above) * step / (count + 1)
                case (let above?, nil): above + step
                case (nil, let below?): below - count + step - 1
                case (nil, nil): step
                }
            }
            start = end + 1
        }
        // After many moves to the same place, there is no number left in between.
        if !zip(places, places.dropFirst()).allSatisfy({ $0.isAbove($1) }) {
            for index in places.indices { places[index].position = Double(index + 1) }
        }
        for place in places { state.entries[place.id]?.position = place.position }
        return true
    }

    /// The most that can stay where they are, which is the longest run of them that is in order.
    private static func inOrder(_ places: [Place]) -> [Int] {
        var runs: [[Int]] = []
        for (index, place) in places.enumerated() {
            guard place.position != nil else {
                runs.append([])
                continue
            }
            let before = runs.filter { $0.last.map { places[$0].isAbove(place) } ?? false }
            runs.append((before.max { $0.count < $1.count } ?? []) + [index])
        }
        return runs.max { $0.count < $1.count } ?? []
    }

    /// Follow the shared order when devices disagree. Otherwise keep gaps for local servers on first sync.
    mutating func arrange() {
        let positioned = places.filter { $0.position != nil }
        let sorted = positioned.sorted { $0.isAbove($1) }
        // A partial first fetch may already match our list. pending() will assign positions
        // to the remaining servers in place once the whole fetch has finished.
        if !state.isMerged, positioned.map(\.id) == sorted.map(\.id) { return }
        let ranks = Dictionary(
            uniqueKeysWithValues: sorted.enumerated().compactMap { rank, place in
                state.entries[place.id].map { ($0.local, rank) }
            })
        let arranged = servers.enumerated().sorted {
            (ranks[$0.element.id] ?? .max, $0.offset) < (ranks[$1.element.id] ?? .max, $1.offset)
        }.map(\.element)
        guard arranged.map(\.id) != servers.map(\.id) else { return }
        servers = arranged
        hasChanges = true
    }

    // MARK: Changes

    mutating func receive(_ theirs: SyncedServer, id: UUID, record: Data) {
        var entry = state.entries[id] ?? ServerSync.Entry(local: twin(of: theirs, id: id) ?? unused(id))
        // Will be gone from there soon.
        guard !entry.isRemoved else { return }
        if state.entries[id] == nil, entry.local != id, index(id) == nil { redirect(id, to: entry.local) }
        state.entries[id] = entry
        var merged = theirs
        if let mine = current(id) {
            merged = entry.known?.merging(mine, theirs) ?? theirs.pinning(mine.pins)
        }
        entry.known = theirs
        entry.record = record
        entry.isUnreadable = false
        put(merged, id: id, entry: entry)
    }

    /// Others may have come first that lead through this one.
    private mutating func redirect(_ id: UUID, to local: UUID) {
        for (index, server) in servers.enumerated() {
            guard let through = server.through, through.contains(where: { $0.server == id }) else { continue }
            servers[index].through = through.map {
                var jump = $0
                if jump.server == id { jump.server = local }
                return jump
            }
            hasChanges = true
        }
    }

    mutating func put(_ content: SyncedServer, id: UUID, entry: ServerSync.Entry) {
        state.entries[id] = entry
        state.entries[id]?.position = content.position
        guard current(id) != content else { return }
        hasChanges = true
        let server = local(content.server, id: entry.local)
        if let index = index(entry.local) {
            servers[index] = server.withKeys(of: servers[index])
        } else {
            servers.append(server)
        }
        pins[entry.local] = content.pins.map(RemotePath.init(bytes:))
    }

    mutating func remove(_ id: UUID) {
        // If it was removed here as well, there may be a new one with the same identity.
        guard let entry = state.entries.removeValue(forKey: id), !entry.isRemoved, let index = index(entry.local)
        else { return }
        servers.remove(at: index)
        hasChanges = true
    }

    /// The one in the list that the user would take for the same, if iCloud does not know that yet.
    private func twin(of theirs: SyncedServer, id: UUID) -> UUID? {
        let known = Set(state.entries.values.map(\.local))
        let candidates = servers.filter { !known.contains($0.id) }
        if candidates.contains(where: { $0.id == id }) { return id }
        let server = local(theirs.server, id: id)
        let twins = candidates.filter {
            $0.withoutKeys.isSameConnection(as: server) && $0.folder == server.folder
        }
        return (twins.first { $0.name == server.name } ?? twins.first)?.id
    }

    private func unused(_ id: UUID) -> UUID { index(id) == nil ? id : UUID() }
}
