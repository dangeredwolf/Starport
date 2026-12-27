import StarportCore
import UIKit

/// The servers, and next to them the files of one. On a phone, one after the other.
final class MainViewController: UISplitViewController, UISplitViewControllerDelegate, UINavigationControllerDelegate,
    Commands
{
    private let app: AppContext
    let servers: ServersViewController
    let folders = UINavigationController()
    private let observers = Observers()

    init(app: AppContext) {
        self.app = app
        servers = ServersViewController(app: app)
        super.init(style: .doubleColumn)
        delegate = self
        preferredDisplayMode = .oneBesideSecondary
        preferredSplitBehavior = .tile
        let list = UINavigationController(rootViewController: servers)
        list.navigationBar.prefersLargeTitles = true
        setViewController(list, for: .primary)
        setViewController(folders, for: .secondary)
        folders.viewControllers = [makeNothing()]
        servers.onOpen = { [weak self] in self?.open($0, folder: $1) }
        folders.delegate = self
        observers.observe(Connections.didChange, from: app.connections) { [weak self] notification in
            guard let closed = notification.userInfo?["closed"] as? Connection else { return }
            self?.disconnected(closed)
        }
        observers.observe(ServerList.didChange, from: app.servers) { [weak self] _ in self?.updateNothing() }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    // MARK: Going places

    /// The folders that are open, the one on the screen last.
    var trail: [FolderViewController] { folders.viewControllers.compactMap { $0 as? FolderViewController } }
    var server: SavedServer? { trail.last?.server }

    func open(_ server: SavedServer, folder: RemotePath? = nil) {
        if let first = trail.first, first.server == server, first.start == folder {
            // Already there. On an iPad, this goes back to the start, like tabs do.
            if !isCollapsed || topViewController is ServersViewController { folders.popToRootViewController(animated: true) }
        } else {
            folders.setViewControllers(
                [FolderViewController(app: app, server: server, folder: folder)], animated: false)
        }
        updateSelection()
        show(.secondary)
        if displayMode == .oneOverSecondary { hide(.primary) }
    }

    /// Marks it in the list, if it is there.
    private func updateSelection() {
        servers.selected = trail.last.map { .init(server: $0.server.id, folder: $0.folder ?? $0.start) }
    }

    func navigationController(
        _ controller: UINavigationController, didShow shown: UIViewController, animated: Bool
    ) { updateSelection() }

    private var topViewController: UIViewController? {
        (viewController(for: .primary) as? UINavigationController)?.topViewController
    }

    /// From a link such as `sftp://example.com/var/www`.
    func open(_ url: URL) {
        guard let target = app.servers.server(for: url) else { return }
        guard let known = app.servers[target.id] else {
            // Links can come from anywhere, so nothing connects before the user has seen where they lead.
            let ask = { [self] in servers.connect(to: target, from: self) }
            if presentedViewController == nil { ask() } else { dismiss(animated: true, completion: ask) }
            return
        }
        presentedViewController?.dismiss(animated: true)
        let isAbsolute = target.folder.hasPrefix("/")
        if target.folder == known.folder || target.folder.isEmpty {
            open(known)
        } else if isAbsolute || known.kind.hasTopList {
            open(known, folder: RemotePath(isAbsolute ? target.folder : "/" + target.folder))
        } else {
            // Only the server can tell where its home folder is.
            open(target)
        }
    }

    private func disconnected(_ connection: Connection) {
        guard trail.contains(where: { $0.browser.connection === connection }) else { return }
        presentedViewController?.dismiss(animated: true)
        folders.setViewControllers([makeNothing()], animated: false)
        servers.selected = nil
        updateNothing()
        show(.primary)
    }

    private func makeNothing() -> UIViewController {
        NothingViewController(app: app) { [weak self] in self?.connectToServer() }
    }

    private func updateNothing() {
        (folders.topViewController as? NothingViewController)?.setNeedsUpdateContentUnavailableConfiguration()
    }

    func splitViewController(
        _ controller: UISplitViewController, topColumnForCollapsingToProposedTopColumn proposed: Column
    ) -> Column {
        server == nil ? .primary : .secondary
    }

    // MARK: Windows

    static let activityType = "\(Bundle.main.bundleIdentifier ?? "Starport").folder"

    /// For opening a folder in a window of its own, or to come back to it.
    static func activity(_ server: SavedServer, _ folders: [RemotePath]) -> NSUserActivity {
        let activity = NSUserActivity(activityType: activityType)
        activity.title = folders.last?.displayName ?? server.title
        var info: [String: Any] = ["folders": folders.map(\.bytes)]
        info["server"] = try? JSONEncoder().encode(server)
        activity.addUserInfoEntries(from: info)
        activity.targetContentIdentifier = server.id.uuidString
        return activity
    }

    var activity: NSUserActivity? {
        guard let server else { return nil }
        return Self.activity(server, trail.compactMap(\.browser.folder))
    }

    func restore(_ activity: NSUserActivity) {
        guard activity.activityType == Self.activityType,
            let data = activity.userInfo?["server"] as? Data,
            var server = try? JSONDecoder().decode(SavedServer.self, from: data)
        else { return }
        // It may have been changed since.
        if let current = app.servers[server.id] {
            guard current.isSameConnection(as: server) else { return open(current) }
            server = current
        }
        let paths = (activity.userInfo?["folders"] as? [Data] ?? []).map(RemotePath.init(bytes:))
        guard !paths.isEmpty else { return open(server) }
        folders.setViewControllers(
            paths.map { FolderViewController(app: app, server: server, folder: $0) }, animated: false)
        updateSelection()
        show(.secondary)
    }

    // MARK: Commands

    override var canBecomeFirstResponder: Bool { true }

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        switch action {
        case #selector(goBack): folders.viewControllers.count > 1
        default: super.canPerformAction(action, withSender: sender)
        }
    }

    func connectToServer() { servers.connectToServer() }
    func goBack() { folders.popViewController(animated: true) }
    func showTransfers() { TransfersViewController.present(from: self, app: app) }
}

/// Fills the space for files while there are none.
private final class NothingViewController: UIViewController {
    private let app: AppContext
    private let connect: () -> Void

    init(app: AppContext, connect: @escaping () -> Void) {
        self.app = app
        self.connect = connect
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func updateContentUnavailableConfiguration(using state: UIContentUnavailableConfigurationState) {
        guard !app.servers.servers.isEmpty else {
            contentUnavailableConfiguration = UIContentUnavailableConfiguration.welcome(connect: connect)
            return
        }
        var content = UIContentUnavailableConfiguration.empty()
        content.image = UIImage(systemName: "server.rack")
        content.text = String(localized: "No Server Selected")
        content.secondaryText = String(localized: "Choose one in the sidebar, or connect to a new one.")
        contentUnavailableConfiguration = content
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
    }
}
