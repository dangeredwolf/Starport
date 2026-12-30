import AppKit
import StarportCore

/// What the whole app shares. Tests make their own, to stay clear of the user's files and Keychain.
final class AppContext {
    let secrets: any SecretStore
    let certificates: TrustedCertificates
    let servers: ServerList
    /// Used instead of `~/.ssh/config`.
    private let sshConfig: String?
    var ssh: SshSetup {
        #if MAC_APP_STORE
        if sshConfig == nil { return .system(configFile: SandboxAccess.current?.sshConfig ?? "none") }
        #endif
        return .system(configFile: sshConfig)
    }
    let dialogs: any Dialogs
    private(set) lazy var connections = Connections(app: self)
    private(set) lazy var transfers = TransferCenter(app: self, folder: keepsTransfers ? folder : nil)
    let previews = PreviewCache()
    private(set) lazy var edits = EditCenter(app: self, folder: folder.appending(path: "Edits"))
    private(set) lazy var drives = DriveCenter(app: self, folder: folder)
    private(set) lazy var tunnels = Tunnels(app: self, folder: folder)
    /// Folders that are being synchronized right now.
    var syncs: [FolderSync] = []
    /// Minimized jobs stay in Transfers until restored or cleared, including their final reports.
    static let syncsChanged = Notification.Name("BackgroundSyncsChanged")
    var backgroundSyncs: [FolderSync] = [] {
        didSet { updateSyncs() }
    }

    func updateSyncs() {
        NotificationCenter.default.post(name: Self.syncsChanged, object: self)
    }

    let folder: URL
    /// Whether they go on after the app was closed.
    private let keepsTransfers: Bool

    private var networkWatcher: NetworkWatcher?
    private var wakeObserver: (any NSObjectProtocol)?

    init(
        folder: URL, secrets: any SecretStore, sshConfig: String? = nil, dialogs: any Dialogs = SheetDialogs(),
        keepsTransfers: Bool = true
    ) {
        self.secrets = secrets
        self.dialogs = dialogs
        self.sshConfig = sshConfig
        self.folder = folder
        self.keepsTransfers = keepsTransfers
        servers = ServerList(folder: folder)
        certificates = TrustedCertificates(folder: folder)
    }

    /// Whether somebody only tries things out, and wants their Mac to stay as it is.
    private(set) static var isTrial = false

    /// The real one. `SupportFolder` and `SSHConfig` can be given as launch arguments, to try
    /// things out without touching one's own settings.
    static func standard() -> AppContext {
        let defaults = UserDefaults.standard
        isTrial = defaults.string(forKey: "SupportFolder") != nil
        let folder = defaults.string(forKey: "SupportFolder").map { URL(filePath: $0) }
            ?? URL.applicationSupportDirectory.appending(path: "Starport")
        #if MAC_APP_STORE
        SandboxAccess.current = SandboxAccess(folder: folder)
        #endif
        Preferences.open(folder)
        Staging.keep(in: folder)
        return AppContext(
            folder: folder, secrets: isTrial ? Keychain() : Keychain.standard, sshConfig: defaults.string(forKey: "SSHConfig"))
    }

    /// With the same servers and passwords, but it never asks the user for anything.
    func quiet() -> AppContext {
        AppContext(
            folder: folder, secrets: secrets, sshConfig: sshConfig, dialogs: SilentDialogs(), keepsTransfers: false)
    }

    /// How many files need the user to do something about them.
    func updateBadge() {
        let count = edits.edits.count { $0.needsAttention } + drives.stuckCount
        NSApp.dockTile.badgeLabel = count == 0 ? nil : String(count)
    }

    func watchNetwork() {
        networkWatcher = NetworkWatcher { [weak self] in self?.networkChanged() }
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.networkChanged() }
        }
    }
}
