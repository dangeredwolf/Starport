import Foundation
import StarportCore

/// A saved server and its pinned folders, the way all devices of the user get to see them.
nonisolated struct SyncedServer: Codable, Equatable, Sendable {
    /// Goes by the identity that it has in iCloud, and so do those on the way to it. Says nothing about SSH
    /// keys, as a file on one Mac or a key on one iPhone means nothing anywhere else.
    var server: SavedServer
    var pins: [Data]
    /// Those with a lower one are above it in the list. Moving a server only changes its own. If two are the
    /// same, their identities decide.
    var position: Double?
    /// Absent on records written before versioning. A reader that cannot preserve
    /// every field must leave the record to a newer version.
    var format: Int? = ServerSync.State.latestFormat

    /// Each device may have pinned them in another order.
    static func == (one: Self, other: Self) -> Bool {
        one.server == other.server && one.position == other.position && Set(one.pins) == Set(other.pins)
    }

    /// Where it leads, which is all or nothing: the host of one device and the user of another would make for
    /// a server that nobody has asked for.
    private var place: SavedServer {
        var place = server
        place.name = ""
        place.icon = nil
        place.iconColor = nil
        return place
    }

    /// What comes out when this was changed to `mine` here and to `theirs` elsewhere. If both have changed the
    /// same thing, it is as it is here.
    func merging(_ mine: Self, _ theirs: Self) -> Self {
        var merged = theirs
        if mine.place != place { merged.server = mine.server }
        merged.server.name = mine.server.name == server.name ? theirs.server.name : mine.server.name
        merged.server.icon = mine.server.icon == server.icon ? theirs.server.icon : mine.server.icon
        merged.server.iconColor = mine.server.iconColor == server.iconColor
            ? theirs.server.iconColor : mine.server.iconColor
        merged.position = mine.position == position ? theirs.position : mine.position
        let unpinned = Set(pins).subtracting(mine.pins)
        merged.pins.removeAll(where: unpinned.contains)
        return merged.pinning(mine.pins.filter { !pins.contains($0) })
    }

    /// With these as well.
    func pinning(_ others: [Data]) -> Self {
        var result = self
        result.pins += others.filter { !pins.contains($0) }
        return result
    }
}

nonisolated extension SavedServer {
    /// Without what only this device knows about.
    var withoutKeys: SavedServer {
        var server = self
        server.sshKey = nil
        server.through = through?.map(\.withoutKey)
        return server
    }

    /// With the keys that `other` uses to get to the same servers.
    func withKeys(of other: SavedServer) -> SavedServer {
        var server = self
        server.sshKey = other.sshKey
        server.through = through?.map { jump in
            other.through?.first { $0.withoutKey == jump.withoutKey } ?? jump
        }
        return server
    }
}

nonisolated private extension SavedJump {
    var withoutKey: SavedJump {
        var jump = self
        jump.sshKey = nil
        return jump
    }
}
