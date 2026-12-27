import AppIntents
import StarportCore

/// A saved server, to choose in a shortcut.
struct ServerEntity: AppEntity {
    static let typeDisplayRepresentation = TypeDisplayRepresentation(name: "Server")
    static let defaultQuery = ServerQuery()

    let id: UUID
    @Property(title: "Name") var name: String
    @Property(title: "Address") var address: String
    private let symbol: String

    init(_ server: SavedServer) {
        id = server.id
        symbol = server.symbol
        name = server.title
        address = server.subtitle
    }

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(title: "\(name)", subtitle: "\(address)", image: .init(systemName: symbol))
    }
}

struct ServerQuery: EntityStringQuery {
    @Dependency var support: ShortcutSupport

    @MainActor
    func entities(for ids: [UUID]) async throws -> [ServerEntity] {
        ids.compactMap { support.app.servers[$0] }.map(ServerEntity.init)
    }

    @MainActor
    func entities(matching text: String) async throws -> [ServerEntity] {
        support.app.servers.servers
            .filter { $0.title.localizedStandardContains(text) || $0.subtitle.localizedStandardContains(text) }
            .map(ServerEntity.init)
    }

    @MainActor
    func suggestedEntities() async throws -> [ServerEntity] {
        support.app.servers.servers.map(ServerEntity.init)
    }
}

struct RemoteItemEntity: TransientAppEntity {
    static let typeDisplayRepresentation = TypeDisplayRepresentation(
        name: "Item on Server", numericFormat: "\(placeholder: .int) items on server")

    @Property(title: "Name") var name: String
    @Property(title: "Path") var path: String
    @Property(title: "Is Folder") var isFolder: Bool
    @Property(title: "Size in Bytes") var size: Int?
    @Property(title: "Date Modified") var modified: Date?

    init() {}

    init(_ path: RemotePath, _ item: FileItem) {
        name = item.name
        self.path = path.text
        isFolder = item.isFolder
        size = item.isFolder ? nil : item.size.map { Int(clamping: $0) }
        modified = item.modified
    }

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(
            title: "\(name)", subtitle: "\(path)", image: .init(systemName: isFolder ? "folder" : "doc"))
    }
}

enum IfExists: String, AppEnum {
    case keepBoth, replace, fail

    static let typeDisplayRepresentation = TypeDisplayRepresentation(name: "If the Name Is Taken")
    static let caseDisplayRepresentations: [IfExists: DisplayRepresentation] = [
        .keepBoth: "Keep Both", .replace: "Replace", .fail: "Stop",
    ]

    var existing: Existing {
        switch self {
        case .keepBoth: .keepBoth
        case .replace: .replace
        case .fail: .fail
        }
    }
}
