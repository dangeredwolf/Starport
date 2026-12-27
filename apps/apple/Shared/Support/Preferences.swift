import Foundation
import StarportCore

/// What the user has set. Most of it means the same in all of Starport's apps, and is kept by the core.
enum Preferences {
    static let didChange = Notification.Name("PreferencesDidChange")

    /// What only concerns this app, such as how windows are arranged. Tests use another, to leave the
    /// user's settings alone.
    static var store = UserDefaults.standard
    static var savesLayout: Bool { store == .standard }

    // MARK: What all apps have in common

    /// Forgotten when the app ends, until `open` says where to keep it.
    private static var shared = SettingsStore(folder: nil)
    private(set) static var settings = shared.current()

    static func open(_ folder: URL?) {
        shared = SettingsStore(folder: folder?.path)
        settings = shared.current()
    }

    static func change(_ change: SettingChange) {
        guard shared.change(change: change) else { return }
        settings = shared.current()
        NotificationCenter.default.post(name: didChange, object: nil)
    }

    static var showsHiddenFiles: Bool {
        get { settings.showHiddenFiles }
        set { change(.showHiddenFiles(value: newValue)) }
    }

    static var foldersOnTop: Bool {
        get { settings.foldersOnTop }
        set { change(.foldersOnTop(value: newValue)) }
    }

    /// Whether servers appear in Finder. Only on the Mac.
    static var mountsServers: Bool {
        get { settings.drives != .onRequest }
        set { change(.drives(value: newValue ? .mount : .onRequest)) }
    }

    /// The size in bytes up to which files are downloaded for Quick Look without asking.
    static var previewLimit: UInt64 {
        get { settings.previewLimit }
        set { change(.previewLimit(value: newValue)) }
    }

    /// How long transfers stay in the list once they are done. `nil` if they stay.
    static var clearDelay: Duration? { shared.clearDelayMilliseconds().map { .milliseconds($0) } }

    /// What to do with everything whose name is taken. `nil` if the user wants to be asked.
    static var conflictAnswer: ConflictAnswer? { shared.conflictAnswer() }

    /// Whether to tell the user that something is done, given how long it took.
    static func isWorthTelling(_ time: Duration) -> Bool {
        shared.isWorthTelling(milliseconds: UInt64(clamping: Int64(time / .milliseconds(1))))
    }

    // MARK: What only this one has

    static func set(_ value: Any, _ key: String) {
        store.set(value, forKey: key)
        NotificationCenter.default.post(name: didChange, object: nil)
    }
}
