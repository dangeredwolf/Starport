import Foundation
import StarportCore
import Testing

@testable import Starport

/// Behaves like iCloud: only who knows the latest version of a record may change it.
private final class FakeCloud {
    private struct Event {
        let id: UUID
        /// Nothing if it was removed.
        let content: Data?
    }

    private var log: [Event] = []

    var ids: Set<UUID> {
        log.reduce(into: []) { if $1.content == nil { $0.remove($1.id) } else { $0.insert($1.id) } }
    }

    var texts: [String] { log.compactMap(\.content).map { String(decoding: $0, as: UTF8.self) } }

    private func version(_ id: UUID) -> Data {
        Data(String(log.lastIndex { $0.id == id }.map { $0 + 1 } ?? 0).utf8)
    }

    private func change(_ id: UUID) -> ServerSync.Change {
        .init(id: id, content: log.last { $0.id == id }?.content, record: version(id))
    }

    func put(_ content: Data, id: UUID) { log.append(Event(id: id, content: content)) }

    /// Tells `sync` what it does not know yet.
    func fetch(_ sync: ServerSync, from start: Int?) -> Int {
        let ids = Set(log.dropFirst(start ?? 0).map(\.id))
        // Those who start from the beginning do not get to know what is gone.
        let removed = start == nil ? [] : Array(ids.subtracting(self.ids))
        sync.receive(ids.intersection(self.ids).map(change), removed: removed)
        return log.count
    }

    /// Whether anybody else was faster.
    func send(_ sync: ServerSync) -> Bool {
        var hasConflicts = false
        let (saves, removals) = sync.pending()
        for id in saves {
            guard let content = sync.content(id) else { continue }
            if ids.contains(id), sync.state.entries[id]?.record != version(id) {
                hasConflicts = true
                sync.receive([change(id)])
            } else {
                put(content, id: id)
                sync.sent(id, content: content, record: version(id))
            }
        }
        for id in removals {
            if ids.contains(id) { log.append(Event(id: id, content: nil)) }
            sync.removed(id)
        }
        return hasConflicts
    }
}

private final class Device {
    let folder = URL.temporaryDirectory.appending(path: UUID().uuidString)
    private let cloud: FakeCloud
    private(set) var list: ServerList
    private(set) var sync: ServerSync
    /// Nothing to start from the beginning.
    private var position: Int?
    private var beforeRefetch: Int?

    init(_ cloud: FakeCloud, _ servers: [SavedServer] = []) throws {
        self.cloud = cloud
        list = ServerList(folder: folder)
        try list.add(servers)
        sync = ServerSync(list: list, folder: folder)
        sync.start()
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    func restart() {
        list = ServerList(folder: folder)
        sync = ServerSync(list: list, folder: folder)
        sync.start()
        if sync.state.refetch == .running { position = nil }
        if sync.state.refetch == .due, let beforeRefetch { position = beforeRefetch }
    }

    /// Whether there is more to fetch, as it has to start from the beginning.
    func fetch() -> Bool {
        let latest = cloud.fetch(sync, from: position)
        guard !sync.needsSaving else { return false }
        let startsOver = sync.fetched()
        beforeRefetch = startsOver ? latest : nil
        position = startsOver ? nil : latest
        sync.change { $0.isMerged = true }
        return startsOver
    }

    func synchronize() {
        while fetch() {}
        while cloud.send(sync) {}
    }

    func fetchEverything() { position = nil }

    func pins(_ server: SavedServer) -> Set<String> { Set(list.pinned(on: server.id).map(\.text)) }
}

extension AppTests {
    @Suite struct Syncing {
        private let web = SavedServer(name: "Web", host: "example.com", user: "me", folder: "/srv")

        @Test func serversAndPinsGetToOtherDevices() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud), try Device(cloud))
            try mac.list.pin([RemotePath("/etc"), RemotePath(bytes: Data([0x2f, 0xe9]))], on: web)
            mac.synchronize()
            phone.synchronize()
            #expect(phone.list.servers == [web])
            #expect(phone.list.pinned(on: web.id) == mac.list.pinned(on: web.id))

            var renamed = web
            renamed.name = "Website"
            renamed.chosenIcon = .globe
            renamed.chosenColor = .green
            try phone.list.save(renamed)
            phone.list.unpin([RemotePath("/etc")], on: web.id)
            phone.synchronize()
            mac.synchronize()
            #expect(mac.list.servers == [renamed] && mac.list.pinned(on: web.id).count == 1)

            // Nothing goes back and forth for no reason.
            let count = cloud.texts.count
            for device in [phone, mac, phone] { device.synchronize() }
            #expect(cloud.texts.count == count)

            try mac.list.remove(web.id)
            mac.synchronize()
            phone.synchronize()
            #expect(phone.list.servers.isEmpty && phone.list.pinned(on: web.id).isEmpty && cloud.ids.isEmpty)
            #expect(mac.list.removedHere == [web.id] && phone.list.removedHere.isEmpty)
            #expect(mac.sync.state.entries.isEmpty && phone.sync.state.entries.isEmpty)
        }

        @Test func changesOnBothSidesAreCombined() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
            try mac.list.pin([RemotePath("/a"), RemotePath("/b")], on: web)
            mac.synchronize()
            phone.synchronize()

            // Neither has a connection.
            var renamed = web
            renamed.name = "Website"
            renamed.chosenColor = .purple
            try mac.list.save(renamed)
            mac.list.unpin([RemotePath("/a")], on: web.id)
            try mac.list.pin([RemotePath("/c")], on: web)
            var moved = web
            moved.host = "example.org"
            moved.port = 2222
            try phone.list.save(moved)
            try phone.list.pin([RemotePath("/d")], on: web)

            for device in [mac, phone, mac] { device.synchronize() }
            #expect(mac.list.servers == phone.list.servers)
            let server = try #require(mac.list.servers.first)
            #expect(server.name == "Website" && server.host == "example.org" && server.port == 2222)
            #expect(server.chosenColor == .purple)
            #expect(mac.pins(web) == ["/b", "/c", "/d"] && phone.pins(web) == mac.pins(web))
        }

        @Test func whoeverIsLaterNoticesConflicts() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            try mac.list.pin([RemotePath("/a")], on: web)
            mac.synchronize()
            // Sends without looking first.
            try phone.list.pin([RemotePath("/b")], on: web)
            #expect(cloud.send(phone.sync))
            #expect(!cloud.send(phone.sync))
            mac.synchronize()
            #expect(mac.pins(web) == ["/a", "/b"] && phone.pins(web) == ["/a", "/b"])
        }

        @Test func whatIsOnBothIsNotThereTwice() throws {
            let cloud = FakeCloud()
            var twin = web
            twin.id = UUID()
            twin.name = "example"
            var other = web
            other.id = UUID()
            other.folder = "/other"
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud, [twin, other]))
            try mac.list.pin([RemotePath("/a")], on: web)
            try phone.list.pin([RemotePath("/b")], on: twin)
            for device in [mac, phone, mac, phone] { device.synchronize() }
            #expect(cloud.ids == [web.id, other.id])
            // Transfers and the like still know it by the old identity.
            #expect(phone.list.servers.map(\.id) == [twin.id, other.id] && phone.list.servers[0].name == "Web")
            #expect(mac.list.servers.count == 2)
            #expect(mac.pins(web) == ["/a", "/b"] && phone.pins(twin) == ["/a", "/b"])

            // Also if it is only known by that on one of them.
            var inner = SavedServer(name: "Database", host: "db.internal")
            inner.through = [SavedJump(Jump(server: twin.id.uuidString, host: "", port: nil, user: "", sshKey: nil))]
            try phone.list.save(inner)
            phone.synchronize()
            mac.synchronize()
            #expect(mac.list[inner.id]?.through?.first?.server == web.id)
            try phone.list.remove(twin.id)
            phone.synchronize()
            mac.synchronize()
            #expect(mac.list[web.id] == nil && mac.list.servers.count == 2)
        }

        @Test func serversBehindOthersAreRecognized() throws {
            func chain() -> [SavedServer] {
                var servers = ["Root", "Zmiddle", "Aleaf"].map { SavedServer(name: $0, host: $0) }
                for index in 1...2 {
                    let id = servers[index - 1].id.uuidString
                    servers[index].through = [SavedJump(Jump(server: id, host: "", port: nil, user: "", sshKey: nil))]
                }
                return servers
            }
            let cloud = FakeCloud()
            let (here, there) = (chain(), chain())
            let (mac, phone) = (try Device(cloud, here), try Device(cloud, there))
            for device in [mac, phone, mac] { device.synchronize() }
            #expect(phone.list.servers == there && mac.list.servers == here && cloud.ids.count == 3)

            // The one on the way comes later, and has another identity here.
            let late = try Device(cloud, [there[0]])
            let contents = try here.map { try #require(mac.sync.content($0.id)) }
            func change(_ index: Int) -> ServerSync.Change {
                .init(id: here[index].id, content: contents[index], record: Data())
            }
            late.sync.receive([change(1)])
            late.sync.receive([change(0)])
            #expect(late.list[here[1].id]?.through?.first?.server == there[0].id)
        }

        @Test func whatCannotBeSavedIsNotRemovedElsewhere() throws {
            for restarts in [true, false] {
                let cloud = FakeCloud()
                let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
                mac.synchronize()
                phone.synchronize()
                try mac.list.pin([RemotePath("/a")], on: web)
                mac.synchronize()
                let blocked = phone.folder.appending(path: "Pins.json")
                try? FileManager.default.removeItem(at: blocked)
                try FileManager.default.createDirectory(
                    at: blocked.appending(path: "x"), withIntermediateDirectories: true)
                phone.synchronize()
                #expect(phone.sync.needsSaving && phone.sync.pending().saves.isEmpty)
                try FileManager.default.removeItem(at: blocked)
                if restarts { phone.restart() } else { phone.sync.start() }
                #expect(!phone.sync.needsSaving)
                for device in [phone, mac] { device.synchronize() }
                #expect(phone.pins(web) == ["/a"] && mac.pins(web) == ["/a"])
                phone.restart()
                #expect(phone.pins(web) == ["/a"])
            }
        }

        @Test func removalsBeforeTheFirstMergeCount() throws {
            let cloud = FakeCloud()
            let mac = try Device(cloud, [web])
            mac.synchronize()
            let phone = try Device(cloud)
            _ = cloud.fetch(phone.sync, from: nil)
            try phone.list.remove(web.id)
            #expect(phone.sync.pending().removals.isEmpty)
            phone.synchronize()
            mac.synchronize()
            #expect(cloud.ids.isEmpty && mac.list.servers.isEmpty && phone.list.servers.isEmpty)
        }

        @Test func keysStayWhereTheyAre() throws {
            let cloud = FakeCloud()
            var server = web
            server.sshKey = "/Users/me/.ssh/secret"
            let jump = Jump(server: nil, host: "gate", port: nil, user: "me", sshKey: "/Users/me/.ssh/secret")
            server.through = [SavedJump(jump)]
            let (mac, phone) = (try Device(cloud, [server]), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            #expect(!cloud.texts.contains { $0.contains("secret") })
            var received = try #require(phone.list.servers.first)
            #expect(received.sshKey == nil && received.through?.first?.host == "gate")
            #expect(received.through?.first?.sshKey == nil)

            received.sshKey = "phone"
            received.name = "Website"
            try phone.list.save(received)
            phone.synchronize()
            mac.synchronize()
            server.name = "Website"
            #expect(mac.list.servers == [server])
            #expect(phone.list.servers.first?.sshKey == "phone")
        }

        private func hosts(_ device: Device) -> String { device.list.servers.map(\.host).joined() }

        @Test func serversAreInTheSameOrderEverywhere() throws {
            let cloud = FakeCloud()
            let servers = ["a", "b", "c", "d"].map { SavedServer(host: $0) }
            let (mac, phone) = (try Device(cloud, servers), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            #expect(hosts(phone) == "abcd")

            try phone.list.move(servers[0].id, to: 2)
            #expect(phone.sync.pending().saves == [servers[0].id], "the others have not moved")
            phone.synchronize()
            mac.synchronize()
            #expect(hosts(mac) == "bcad")

            // Different ones, while neither has a connection. One of them was also changed.
            try mac.list.move(servers[3].id, to: 0)
            try phone.list.move(servers[1].id, to: 3)
            var renamed = servers[3]
            renamed.name = "Database"
            try phone.list.save(renamed)
            for device in [mac, phone, mac] { device.synchronize() }
            #expect(hosts(mac) == "dcab" && hosts(phone) == "dcab")
            #expect(mac.list.servers == phone.list.servers && mac.list.servers[0].name == "Database")

            let count = cloud.texts.count
            for device in [phone, mac] {
                device.restart()
                device.synchronize()
            }
            #expect(cloud.texts.count == count && hosts(mac) == "dcab")
        }

        @Test func sameMovesOnBothEndUpTheSame() throws {
            let cloud = FakeCloud()
            let servers = ["a", "b", "c", "d"].map { SavedServer(host: $0) }
            let (mac, phone) = (try Device(cloud, servers), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            // Both to the same gap, so that they get the same position.
            try mac.list.move(servers[2].id, to: 1)
            try phone.list.move(servers[3].id, to: 1)
            for device in [mac, phone, mac] { device.synchronize() }
            #expect(hosts(mac) == hosts(phone) && hosts(mac).first == "a" && hosts(mac).last == "b")

            // Between those two, where there is no room.
            try mac.list.move(servers[0].id, to: 1)
            let expected = hosts(mac)
            for device in [mac, phone, mac] { device.synchronize() }
            #expect(hosts(mac) == expected && hosts(phone) == expected)

            // More often than there are numbers in between.
            for step in 0..<150 {
                try mac.list.move(mac.list.servers[3].id, to: 1)
                if step.isMultiple(of: 10) { mac.synchronize() }
            }
            let last = hosts(mac)
            for device in [mac, phone] { device.synchronize() }
            #expect(hosts(mac) == last && hosts(phone) == last)
        }

        @Test func switchingDatabasesUploadsUneditedServersAndPreservesTheirOrder() throws {
            let development = FakeCloud()
            let production = FakeCloud()
            let servers = ["a", "b", "c", "d"].map { SavedServer(host: $0) }
            let mac = try Device(production, servers)
            let debug = ServerSync(list: mac.list, folder: mac.folder, environment: .development)
            debug.start()
            debug.change { $0.isMerged = true }
            #expect(!development.send(debug))
            #expect(development.ids.count == 4)

            let phone = try Device(production, Array(servers.dropFirst()))
            phone.synchronize()
            mac.restart()
            #expect(!mac.sync.state.isMerged)
            #expect(mac.sync.pending().saves.isEmpty)
            mac.synchronize()
            phone.synchronize()
            #expect(production.ids == development.ids)
            #expect(hosts(mac) == "abcd" && hosts(phone) == "abcd")
            #expect(production.texts.count == 4)
        }

        @Test func newOnesComeAfterThoseInTheCloud() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (
                try Device(cloud, ["a", "b", "c"].map { SavedServer(host: $0) }),
                try Device(cloud, ["x", "c", "a", "y"].map { SavedServer(host: $0) })
            )
            for device in [mac, phone, mac] { device.synchronize() }
            #expect(hosts(mac) == "abcxy" && hosts(phone) == "abcxy")
        }

        @Test func movesWithoutSyncingAreNotUndone() throws {
            let cloud = FakeCloud()
            let servers = ["a", "b", "c"].map { SavedServer(host: $0) }
            let (mac, phone) = (try Device(cloud, servers), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            // It was turned off when that happened.
            try mac.list.move(servers[2].id, to: 0)
            mac.restart()
            var renamed = servers[1]
            renamed.name = "New"
            try phone.list.save(renamed)
            phone.synchronize()
            mac.synchronize()
            phone.synchronize()
            #expect(hosts(mac) == "cab" && hosts(phone) == "cab" && mac.list.servers == phone.list.servers)
        }

        @Test func nothingIsSentBeforeLookingAtWhatIsThere() throws {
            let device = try Device(FakeCloud(), [web])
            #expect(device.sync.pending().saves.isEmpty)
            device.sync.change { $0.isMerged = true }
            #expect(device.sync.pending().saves == [web.id])
        }

        @Test func aLostListIsNotRemovedElsewhere() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
            try mac.list.pin([RemotePath("/a")], on: web)
            mac.synchronize()
            phone.synchronize()
            try "[{".write(to: phone.folder.appending(path: "Servers.json"), atomically: true, encoding: .utf8)
            phone.restart()
            phone.synchronize()
            mac.synchronize()
            #expect(phone.list.servers == [web] && mac.list.servers == [web] && phone.pins(web) == ["/a"])
        }

        @Test func changesSurviveARestart() throws {
            let cloud = FakeCloud()
            let mac = try Device(cloud, [web])
            mac.synchronize()
            var renamed = web
            renamed.name = "Website"
            try mac.list.save(renamed)
            mac.restart()
            #expect(mac.sync.pending().saves == [web.id])
            try mac.list.remove(web.id)
            #expect(mac.sync.pending().removals == [web.id])
            mac.restart()
            #expect(mac.list.servers.isEmpty && mac.sync.pending().removals == [web.id])
        }

        @Test func whatOlderVersionsLeftOutIsFetchedAgain() throws {
            let cloud = FakeCloud()
            var red = web
            red.chosenColor = .red
            let other = SavedServer(host: "example.org")
            let (mac, phone) = (try Device(cloud, [red, other]), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            #expect(phone.sync.state.refetch == nil)

            // As a version without colors would have left it.
            phone.sync.change { state in
                state.format = nil
                state.engine = Data()
                state.entries[web.id]?.known?.server.iconColor = nil
            }
            try phone.list.save(web)
            try mac.list.remove(other.id)
            _ = mac.sync.pending()
            mac.synchronize()
            phone.restart()
            #expect(phone.sync.state.refetch == .due)

            // The user is faster than iCloud, which must not lose the color because of that.
            var renamed = web
            renamed.name = "Website"
            try phone.list.save(renamed)
            #expect(phone.sync.pending().saves.isEmpty && phone.sync.content(web.id) == nil)
            #expect(phone.fetch() && phone.sync.state.engine == nil)
            #expect(phone.sync.pending().saves.isEmpty)
            phone.restart()
            #expect(phone.sync.state.refetch == .due, "it was interrupted")
            #expect(phone.sync.state.engine == Data())
            phone.synchronize()
            mac.synchronize()
            red.name = "Website"
            #expect(phone.sync.state.refetch == nil)
            #expect(phone.list.servers == [red] && mac.list.servers == [red], "the other one stays removed")
        }

        @Test func restartingAFullFetchReplaysDeletions() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            phone.sync.change {
                $0.format = nil
                $0.engine = Data([1])
            }
            phone.restart()
            #expect(phone.fetch())
            try mac.list.remove(web.id)
            _ = mac.sync.pending()
            mac.synchronize()
            // Simulate a partial full fetch having already advanced the engine.
            phone.sync.change { $0.engine = Data([2]) }
            phone.restart()
            #expect(phone.sync.state.engine == Data([1]))
            phone.synchronize()
            #expect(phone.list.servers.isEmpty)
            #expect(phone.sync.state.beforeRefetch == nil)
        }

        @Test func removedServersCanBeSavedAgain() throws {
            let cloud = FakeCloud()
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud))
            mac.synchronize()
            phone.synchronize()
            try mac.list.remove(web.id)
            _ = mac.sync.pending()
            // From a window that still shows it.
            try mac.list.pin([RemotePath("/a")], on: web)
            // Removed there as well.
            try phone.list.remove(web.id)
            for device in [phone, mac, phone] { device.synchronize() }
            #expect(mac.list.servers == [web] && phone.list.servers.count == 1 && cloud.ids.count == 1)
        }

        @Test func protectionIsKept() throws {
            let cloud = FakeCloud()
            var guarded = web
            guarded.isGuarded = true
            // Both have it already, but only one of them asks who is there.
            let (mac, phone) = (try Device(cloud, [web]), try Device(cloud, [guarded]))
            mac.synchronize()
            #expect(cloud.texts.last?.contains("\"format\":1") == true, "older versions still understand it")
            #expect(cloud.texts.last?.contains("requiresPresence") == false)
            for device in [phone, mac] { device.synchronize() }
            #expect(mac.list.servers == [guarded] && phone.list.servers == [guarded])
            #expect(cloud.texts.last?.contains("\"format\":2") == true, "older versions must not lose it")

            // One that has changed something else does not take it back.
            var renamed = guarded
            renamed.name = "Website"
            try mac.list.save(renamed)
            try phone.list.save(web)
            for device in [mac, phone, mac] { device.synchronize() }
            renamed.isGuarded = false
            #expect(mac.list.servers == [renamed] && phone.list.servers == [renamed])
        }

        @Test func newerFieldsAreLeftAloneEvenOnKnownProtocols() throws {
            let cloud = FakeCloud()
            let mac = try Device(cloud, [web])
            mac.synchronize()
            let content = try #require(mac.sync.content(web.id))
            var record = try #require(try JSONSerialization.jsonObject(with: content) as? [String: Any])
            record["format"] = ServerSync.State.latestFormat + 1
            record["futureField"] = "preserve"
            cloud.put(try JSONSerialization.data(withJSONObject: record), id: web.id)
            mac.synchronize()
            var renamed = web
            renamed.name = "Renamed"
            try mac.list.save(renamed)
            mac.synchronize()
            #expect(mac.sync.state.isIncomplete && cloud.texts.last?.contains("preserve") == true)
        }

        @Test func newerVersionsAreLeftAlone() throws {
            let cloud = FakeCloud()
            let mac = try Device(cloud, [web])
            mac.synchronize()
            let content = try #require(mac.sync.content(web.id))
            let newer = String(decoding: content, as: UTF8.self).replacing("\"sftp\"", with: "\"warp\"")
            cloud.put(Data(newer.utf8), id: web.id)
            mac.synchronize()
            #expect(mac.list.servers == [web] && mac.sync.state.isIncomplete)
            var renamed = web
            renamed.name = "Website"
            try mac.list.save(renamed)
            mac.synchronize()
            #expect(cloud.texts.last == newer)

            // Once this one is as new.
            cloud.put(content, id: web.id)
            mac.fetchEverything()
            mac.synchronize()
            #expect(cloud.texts.last?.contains("Website") == true)
        }
    }
}
