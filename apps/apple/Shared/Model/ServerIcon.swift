import Foundation

/// What a server can look like in lists, if the user prefers something else than the usual icon.
nonisolated enum ServerIcon: String, CaseIterable, Identifiable, Sendable {
    // These names are saved, and say nothing about how they are drawn.
    case server, desktop, laptop, drive, database, bucket
    case cloud, globe, network, home, office, work
    case terminal, code, package, lock
    case photos, movies, music, books, games, star

    var id: Self { self }

    var symbol: String {
        switch self {
        case .server: "server.rack"
        case .desktop: "desktopcomputer"
        case .laptop: "laptopcomputer"
        case .drive: "externaldrive"
        case .database: "cylinder.split.1x2"
        case .bucket: "tray.full"
        case .cloud: "cloud"
        case .globe: "globe"
        case .network: "network"
        case .home: "house"
        case .office: "building.2"
        case .work: "briefcase"
        case .terminal: "terminal"
        case .code: "chevron.left.forwardslash.chevron.right"
        case .package: "shippingbox"
        case .lock: "lock"
        case .photos: "photo"
        case .movies: "film"
        case .music: "music.note"
        case .books: "book"
        case .games: "gamecontroller"
        case .star: "star"
        }
    }

    var title: String {
        switch self {
        case .server: String(localized: "Server")
        case .desktop: String(localized: "Desktop Computer")
        case .laptop: String(localized: "Laptop")
        case .drive: String(localized: "Hard Drive")
        case .database: String(localized: "Database")
        case .bucket: String(localized: "Bucket")
        case .cloud: String(localized: "Cloud")
        case .globe: String(localized: "Globe")
        case .network: String(localized: "Network")
        case .home: String(localized: "Home")
        case .office: String(localized: "Office")
        case .work: String(localized: "Briefcase")
        case .terminal: String(localized: "Terminal")
        case .code: String(localized: "Code")
        case .package: String(localized: "Package")
        case .lock: String(localized: "Lock")
        case .photos: String(localized: "Photos")
        case .movies: String(localized: "Movies")
        case .music: String(localized: "Music")
        case .books: String(localized: "Books")
        case .games: String(localized: "Games")
        case .star: String(localized: "Star")
        }
    }
}
