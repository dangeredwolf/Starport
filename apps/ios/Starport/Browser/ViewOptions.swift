import Foundation

/// How folders are shown. The same everywhere, and remembered.
extension Preferences {
    static var showsIcons: Bool {
        get { store.bool(forKey: "ShowIcons") }
        set { set(newValue, "ShowIcons") }
    }

    static var order: FileOrder {
        get {
            var order = FileOrder()
            order.key = store.string(forKey: "SortKey").flatMap(FileOrder.Key.init) ?? .name
            order.ascending = store.object(forKey: "SortAscending") as? Bool ?? true
            order.foldersOnTop = foldersOnTop
            return order
        }
        set {
            store.set(newValue.key.rawValue, forKey: "SortKey")
            set(newValue.ascending, "SortAscending")
        }
    }

    /// Choosing the same again turns it around.
    static func sort(by key: FileOrder.Key) {
        var order = order
        if order.key == key {
            order.ascending.toggle()
        } else {
            order.key = key
            // The latest and the largest are what people look for.
            order.ascending = key != .modified && key != .size
        }
        self.order = order
    }
}

extension FileOrder.Key {
    static let offered: [Self] = [.name, .modified, .size, .kind]

    var title: String {
        switch self {
        case .name: String(localized: "Name")
        case .modified: String(localized: "Date")
        case .size: String(localized: "Size")
        case .kind: String(localized: "Kind")
        case .permissions: String(localized: "Permissions")
        }
    }
}
