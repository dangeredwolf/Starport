import CloudKit
import StarportCore

/// Keeps the servers and pinned folders the same on all devices of the user, by way of their iCloud.
/// Passwords are handled separately by Keychain and never enter CloudKit.
///
/// There is a record for each server. All that iCloud can tell from it is that there is one, as the rest
/// is encrypted.
final class CloudSync {
    /// Only builds that are signed for it can use iCloud, and all others would crash. See Project.xcconfig.
    nonisolated static let container: String? = {
        let name = Bundle.main.object(forInfoDictionaryKey: "StarportCloudContainer") as? String
        return name.flatMap { $0.isEmpty ? nil : $0 }
    }()

    static var isOn: Bool {
        get { Preferences.store.bool(forKey: "SyncsServers") }
        set { Preferences.set(newValue, "SyncsServers") }
    }

    static var syncsPasswords: Bool {
        get { Preferences.store.bool(forKey: Keychain.passwordPreference) }
        set {
            Preferences.set(newValue, Keychain.passwordPreference)
            if newValue { Task { await Keychain.standard.publishExistingPasswords() } }
        }
    }

    /// Whether the user wants this, but has to do something about their account first.
    static func needsAccount() async -> Bool {
        guard isOn || syncsPasswords, let container else { return false }
        let status = try? await CKContainer(identifier: container).accountStatus()
        return status == .noAccount || status == .restricted
    }

    private static let zone = CKRecordZone(zoneName: "Servers")
    private static let recordType = "Server"
    private static let contentKey = "content"

    private let list: ServerList
    private let sync: ServerSync
    private let container: CKContainer
    private let observers = Observers()
    private var engine: CKSyncEngine?
    private var fetching: Task<Void, Never>?
    private var lastFetch: ContinuousClock.Instant?

    /// `activation` is what the system says when the user comes back to the app. Nothing if there is no iCloud.
    init?(list: ServerList, folder: URL, activation: Notification.Name) {
        guard let name = Self.container else { return nil }
        self.list = list
        container = CKContainer(identifier: name)
        // Xcode runs and distributed apps share a local server list, but CloudKit's
        // change tokens and record versions belong to one database only.
        #if DEBUG
        let environment = ServerSync.Environment.development
        #else
        let environment = ServerSync.Environment.production
        #endif
        sync = ServerSync(list: list, folder: folder, environment: environment)
        observers.observe(Preferences.didChange) { [weak self] _ in self?.update() }
        observers.observe(ServerList.didChange, from: list) { [weak self] _ in self?.send() }
        observers.observe(activation) { [weak self] _ in self?.activated() }
        update()
    }

    private func update() {
        guard Self.isOn != (engine != nil) else { return }
        guard Self.isOn else {
            engine = nil
            fetching?.cancel()
            fetching = nil
            return
        }
        sync.start()
        startEngine()
    }

    /// Goes on from where the last one has left off.
    private func startEngine() {
        let state = sync.state.engine.flatMap {
            try? JSONDecoder().decode(CKSyncEngine.State.Serialization.self, from: $0)
        }
        engine = CKSyncEngine(
            .init(database: container.privateCloudDatabase, stateSerialization: state, delegate: self))
        fetch()
    }

    /// iCloud usually tells us when there is something new, but makes no promises.
    private func activated() {
        if sync.needsSaving, engine != nil {
            // Another one asks again for what this one has got.
            engine = nil
            fetching?.cancel()
            fetching = nil
            return update()
        }
        if let lastFetch, lastFetch.duration(to: .now) < .seconds(60) { return }
        fetch()
    }

    private func fetch() {
        guard let engine, fetching == nil else { return }
        lastFetch = .now
        fetching = Task {
            do {
                // Without an account, there would seem to be nothing in it.
                if try await container.accountStatus() == .available {
                    try await engine.fetchChanges()
                    if self.engine === engine { merged() }
                }
            } catch {
                NSLog("Cannot get servers from iCloud: %@", "\(error)")
            }
            if self.engine === engine { fetching = nil }
        }
    }

    /// Now that we know what is there, it can have the rest.
    private func merged() {
        guard !sync.needsSaving else { return }
        if sync.fetched() {
            engine = nil
            fetching = nil
            return startEngine()
        }
        if !sync.state.isMerged {
            engine?.state.add(pendingDatabaseChanges: [.saveZone(Self.zone)])
            sync.change { $0.isMerged = true }
        }
        send()
    }

    private func send() {
        guard let engine else { return }
        let (saves, removals) = sync.pending()
        engine.state.add(
            pendingRecordZoneChanges: saves.map { .saveRecord(Self.recordID($0)) }
                + removals.map { .deleteRecord(Self.recordID($0)) })
    }

    /// The servers stay in the list, but are not the business of this iCloud account any more.
    private func turnOff() {
        sync.change { $0 = .init() }
        Self.isOn = false
    }

    // MARK: Records

    private static func recordID(_ id: UUID) -> CKRecord.ID {
        CKRecord.ID(recordName: id.uuidString, zoneID: zone.zoneID)
    }

    private func record(for id: UUID) -> CKRecord? {
        guard let content = sync.content(id) else { return nil }
        let record = sync.state.entries[id]?.record.flatMap(CKRecord.init(systemFields:))
            ?? CKRecord(recordType: Self.recordType, recordID: Self.recordID(id))
        record.encryptedValues[Self.contentKey] = content
        return record
    }

    private static func content(of record: CKRecord) -> Data? { record.encryptedValues[contentKey] }

    private static func change(_ record: CKRecord) -> ServerSync.Change? {
        guard let id = UUID(uuidString: record.recordID.recordName), record.recordType == recordType else {
            return nil
        }
        return ServerSync.Change(id: id, content: content(of: record), record: record.systemFields)
    }
}

extension CloudSync: CKSyncEngineDelegate {
    func handleEvent(_ event: CKSyncEngine.Event, syncEngine: CKSyncEngine) async {
        // It was turned off in the meantime.
        guard syncEngine === engine else { return }
        switch event {
        case .stateUpdate(let update):
            // It must not go on from here if what it has got until now is not saved.
            guard !sync.needsSaving else { return }
            sync.change { $0.engine = try? JSONEncoder().encode(update.stateSerialization) }
        case .accountChange(let change):
            accountChanged(change.changeType)
        case .fetchedDatabaseChanges(let changes):
            guard let deletion = changes.deletions.first(where: { $0.zoneID == Self.zone.zoneID }) else { return }
            if deletion.reason == .encryptedDataReset {
                // Nobody can read what was there, but we still have it.
                sync.forget()
                fetch()
            } else {
                // The user does not want it to be in iCloud, so it must not be there again right away.
                turnOff()
            }
        case .fetchedRecordZoneChanges(let changes):
            sync.receive(
                changes.modifications.compactMap { Self.change($0.record) },
                removed: changes.deletions.compactMap { UUID(uuidString: $0.recordID.recordName) })
            send()
        case .sentDatabaseChanges(let changes):
            for failure in changes.failedZoneSaves {
                NSLog("Cannot keep servers in iCloud: %@", "\(failure.error)")
            }
        case .sentRecordZoneChanges(let changes):
            sent(changes, by: syncEngine)
        case .didFetchChanges:
            // There was no connection when we have tried that.
            if !sync.state.isMerged || sync.state.refetch != nil, !sync.needsSaving { fetch() }
        case .willFetchChanges, .willFetchRecordZoneChanges, .didFetchRecordZoneChanges, .willSendChanges,
            .didSendChanges:
            break
        @unknown default:
            break
        }
    }

    private func accountChanged(_ change: CKSyncEngine.Event.AccountChange.ChangeType) {
        switch change {
        case .signIn(let user):
            // Whoever this is has not asked for the servers.
            if let account = sync.state.account, account != user.recordName { return turnOff() }
            sync.change { $0.account = user.recordName }
            fetch()
        case .signOut:
            sync.forget()
        case .switchAccounts:
            turnOff()
        @unknown default:
            break
        }
    }

    private func sent(_ changes: CKSyncEngine.Event.SentRecordZoneChanges, by engine: CKSyncEngine) {
        // Only what may work out now. For everything else, the next time is soon enough.
        var again: Set<UUID> = []
        for record in changes.savedRecords {
            guard let id = UUID(uuidString: record.recordID.recordName) else { continue }
            sync.sent(id, content: Self.content(of: record), record: record.systemFields)
            // It may have changed again since.
            again.insert(id)
        }
        for failure in changes.failedRecordSaves {
            guard let id = UUID(uuidString: failure.record.recordID.recordName) else { continue }
            switch failure.error.code {
            case .serverRecordChanged:
                guard let change = failure.error.serverRecord.flatMap(Self.change) else { continue }
                sync.receive([change])
                again.insert(id)
            case .zoneNotFound:
                engine.state.add(pendingDatabaseChanges: [.saveZone(Self.zone)])
                sync.isUnknown(id)
                again.insert(id)
            case .unknownItem:
                sync.isUnknown(id)
                again.insert(id)
            default:
                NSLog("Cannot save a server in iCloud: %@", "\(failure.error)")
            }
        }
        for id in changes.deletedRecordIDs { UUID(uuidString: id.recordName).map(sync.removed) }
        for (id, error) in changes.failedRecordDeletes {
            if [.unknownItem, .zoneNotFound].contains(error.code) {
                UUID(uuidString: id.recordName).map(sync.removed)
            } else {
                NSLog("Cannot remove a server from iCloud: %@", "\(error)")
            }
        }
        engine.state.add(
            pendingRecordZoneChanges: sync.pending().saves.intersection(again).map { .saveRecord(Self.recordID($0)) })
    }

    func nextRecordZoneChangeBatch(
        _ context: CKSyncEngine.SendChangesContext, syncEngine: CKSyncEngine
    ) async -> CKSyncEngine.RecordZoneChangeBatch? {
        guard syncEngine === engine else { return nil }
        let changes = syncEngine.state.pendingRecordZoneChanges.filter(context.options.scope.contains)
        var records: [CKRecord.ID: CKRecord] = [:]
        for case .saveRecord(let id) in changes {
            if let record = UUID(uuidString: id.recordName).flatMap(record) {
                records[id] = record
            } else {
                syncEngine.state.remove(pendingRecordZoneChanges: [.saveRecord(id)])
            }
        }
        return await CKSyncEngine.RecordZoneChangeBatch(pendingChanges: changes) { [records] in records[$0] }
    }
}

nonisolated private extension CKRecord {
    /// Everything but what is in it, which is enough to save it again.
    var systemFields: Data {
        let coder = NSKeyedArchiver(requiringSecureCoding: true)
        encodeSystemFields(with: coder)
        return coder.encodedData
    }

    convenience init?(systemFields: Data) {
        guard let coder = try? NSKeyedUnarchiver(forReadingFrom: systemFields) else { return nil }
        defer { coder.finishDecoding() }
        self.init(coder: coder)
    }
}
