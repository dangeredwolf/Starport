import Foundation
import StarportCore

/// What the whole app shares, and in part also its extensions. Tests make their own.
final class AppContext {
    let folder: URL
    var draftFolder: URL { folder.appending(path: "Drafts") }
    let secrets: any SecretStore
    let certificates: TrustedCertificates
    let servers: ServerList
    let keys: KeyStore
    let dialogs: any Dialogs
    private(set) lazy var connections = Connections(app: self)
    /// The system may put the app somewhere else when it is updated, together with all of its files.
    private(set) lazy var transfers = TransferCenter(
        app: self, folder: transferFolder, roots: [TransferRoot(name: "home", path: NSHomeDirectory())])

    /// Where they are kept. Nothing if they end with this.
    private let transferFolder: URL?
    private let keyStorage: any KeyStorage
    private var networkWatcher: NetworkWatcher?

    /// iOS has no `ssh` with files of its own, so these are used instead.
    var ssh: SshSetup {
        .own(knownHosts: folder.appending(path: "known_hosts").path, keys: keys.ring)
    }

    init(
        folder: URL, secrets: any SecretStore, keys: any KeyStorage, dialogs: any Dialogs, transferFolder: URL? = nil
    ) {
        self.folder = folder
        self.transferFolder = transferFolder
        self.secrets = secrets
        self.dialogs = dialogs
        self.keys = KeyStore(storage: keys)
        keyStorage = keys
        servers = ServerList(folder: folder)
        certificates = TrustedCertificates(folder: folder)
        try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        // Cover drafts from earlier versions even if the editor is never opened.
        if FileManager.default.fileExists(atPath: draftFolder.path) {
            try? Self.excludeFromBackup(draftFolder)
        }
    }

    /// The real one. Only the app itself `keepsTransfers`, as there can be many of an extension at once.
    static func standard(dialogs: any Dialogs, keepsTransfers: Bool = false) -> AppContext {
        Preferences.store = AppGroup.defaults
        Preferences.open(AppGroup.folder)
        return AppContext(
            folder: AppGroup.folder, secrets: Keychain(group: AppGroup.name),
            keys: KeychainKeys(group: AppGroup.name), dialogs: dialogs,
            transferFolder: keepsTransfers ? makeTransferFolder() : nil)
    }

    /// Not where the extensions get to. iOS ends apps that have a file open there while they are asleep.
    private static func makeTransferFolder() -> URL {
        let folder = URL.applicationSupportDirectory.appending(path: "Transfers")
        try? FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        // What has long arrived must not start over because a backup knows no better.
        try? excludeFromBackup(folder)
        Staging.keep(in: folder)
        return folder
    }

    static func excludeFromBackup(_ directory: URL) throws {
        var folder = directory
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try folder.setResourceValues(values)
    }

    /// With the same servers, keys and passwords, but it never asks the user for anything.
    func quiet() -> AppContext {
        AppContext(folder: folder, secrets: secrets, keys: keyStorage, dialogs: SilentDialogs())
    }

    func watchNetwork() {
        networkWatcher = NetworkWatcher { [weak self] in self?.networkChanged() }
    }
}

/// Where the app keeps what its extensions need to know as well.
nonisolated enum AppGroup {
    /// `nil` if the app was signed without one. Then the extensions cannot do much, but the app can.
    static let name: String? = {
        guard let name = Bundle.main.object(forInfoDictionaryKey: "StarportAppGroup") as? String,
            FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: name) != nil
        else { return nil }
        return name
    }()

    static let folder: URL = {
        let container = name.flatMap {
            FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: $0)
        }
        let support = container?.appending(path: "Library/Application Support") ?? .applicationSupportDirectory
        return support.appending(path: "Starport")
    }()

    static var defaults: UserDefaults { name.flatMap { UserDefaults(suiteName: $0) } ?? .standard }
}
