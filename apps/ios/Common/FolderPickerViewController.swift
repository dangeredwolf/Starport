import StarportCore
import UIKit

/// Chooses a folder on a server, to put something there. Goes deeper by pushing more of its kind.
final class FolderPickerViewController: UITableViewController {
    struct Purpose {
        /// Like “Move Here”.
        let action: String
        var isAllowed: (RemotePath) -> Bool = { _ in true }
        let onPick: (RemotePath, Connection) -> Void
        var other: (action: String, onPick: (RemotePath, Connection) -> Void)?
        var onCancel: () -> Void = {}
    }

    private let app: AppContext
    private let server: SavedServer
    private let start: RemotePath?
    private let purpose: Purpose
    private let browser: Browser
    private var items: [FileItem] = []
    private lazy var pick = UIBarButtonItem(
        title: purpose.action,
        primaryAction: UIAction(title: purpose.action) { [weak self] _ in self?.picked(self?.purpose.onPick) })
    private lazy var other = purpose.other.map { other in
        UIBarButtonItem(
            title: other.action,
            primaryAction: UIAction(title: other.action) { [weak self] _ in self?.picked(other.onPick) })
    }
    private lazy var newFolder = UIBarButtonItem(
        image: UIImage(systemName: "folder.badge.plus"),
        primaryAction: UIAction(
            title: String(localized: "New Folder"), image: UIImage(systemName: "folder.badge.plus")
        ) { [weak self] _ in
            self?.askForFolder()
        })

    /// Without a folder, starts where the server says.
    init(app: AppContext, server: SavedServer, folder: RemotePath?, purpose: Purpose) {
        self.app = app
        self.server = server
        self.purpose = purpose
        start = folder
        browser = Browser(app: app)
        super.init(style: .plain)
        title = folder.map { $0 == .root ? server.title : $0.displayName } ?? server.title
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// Starts in `folder`, with the way up behind the back button.
    static func stack(
        app: AppContext, server: SavedServer, folder: RemotePath, purpose: Purpose
    ) -> UINavigationController {
        let navigation = UINavigationController()
        navigation.viewControllers = folder.ancestry.map {
            FolderPickerViewController(app: app, server: server, folder: $0, purpose: purpose)
        }
        return navigation
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        tableView.register(UITableViewCell.self, forCellReuseIdentifier: "folder")
        navigationItem.largeTitleDisplayMode = .never
        navigationItem.rightBarButtonItem = UIBarButtonItem(
            systemItem: .cancel, primaryAction: UIAction { [purpose] _ in purpose.onCancel() })
        toolbarItems = [newFolder, .flexibleSpace()] + (other.map { [$0] } ?? []) + [pick]
        pick.style = .done
        browser.onChange = { [weak self] in self?.update() }
        browser.onContents = { [weak self] items, _ in
            let sorted = await FileOrder().sort(items.filter { !$0.isHidden || Preferences.showsHiddenFiles })
            self?.items = sorted
            self?.tableView.reloadData()
        }
        refreshControl = UIRefreshControl(
            frame: .zero, primaryAction: UIAction { [weak self] _ in self?.browser.refresh() })
        update()
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        navigationController?.setToolbarHidden(false, animated: animated)
        // Those behind the back button wait until they are looked at.
        if browser.location == nil { browser.open(server, folder: start) }
    }

    private func update() {
        let folder = browser.folder
        if let folder, start == nil, folder != .root { title = folder.displayName }
        let isChangeable = folder.map { browser.connection?.isTopList($0) == false } ?? false
        var isReady = false
        switch browser.state {
        case .ready:
            isReady = true
            contentUnavailableConfiguration = items.isEmpty ? UIContentUnavailableConfiguration.emptyFolder : nil
            if !browser.isLoading { refreshControl?.endRefreshing() }
        case .empty, .loading:
            contentUnavailableConfiguration = UIContentUnavailableConfiguration.loading()
        case .failed(let error):
            refreshControl?.endRefreshing()
            contentUnavailableConfiguration = UIContentUnavailableConfiguration.failure(error, server: server) {
                [weak self] in self?.browser.reload()
            }
        }
        newFolder.isEnabled = isReady && isChangeable
        pick.isEnabled = isReady && isChangeable && folder.map(purpose.isAllowed) ?? false
        other?.isEnabled = pick.isEnabled
    }

    private func picked(_ then: ((RemotePath, Connection) -> Void)?) {
        guard let folder = browser.folder, let connection = browser.connection else { return }
        then?(folder, connection)
    }

    private func askForFolder() {
        guard let folder = browser.folder, let connection = browser.connection else { return }
        NamePrompt.newFolder.ask(in: self) { [weak self] name in
            do {
                let new = folder.child(name: name)
                try await connection.session.makeFolder(new)
                connection.changed(folder)
                self?.open(new)
            } catch {
                self?.show(error, String(localized: "Couldn't create the folder"))
            }
        }
    }

    private func open(_ folder: RemotePath) {
        navigationController?.pushViewController(
            FolderPickerViewController(app: app, server: server, folder: folder, purpose: purpose), animated: true)
    }

    // MARK: Rows

    override func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int { items.count }

    override func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        let cell = tableView.dequeueReusableCell(withIdentifier: "folder", for: indexPath)
        let item = items[indexPath.row]
        let symbol = FileKinds.symbol(for: item)
        var content = cell.defaultContentConfiguration()
        content.text = item.name
        content.textProperties.numberOfLines = 1
        content.textProperties.lineBreakMode = .byTruncatingMiddle
        content.textProperties.color = canOpen(item) ? .label : .tertiaryLabel
        content.image = UIImage(systemName: symbol.name)
        content.imageProperties.tintColor = canOpen(item) ? symbol.color : .tertiaryLabel
        content.imageProperties.reservedLayoutSize = CGSize(width: 32, height: 0)
        cell.contentConfiguration = content
        cell.accessoryType = item.isFolder ? .disclosureIndicator : .none
        cell.selectionStyle = canOpen(item) ? .default : .none
        return cell
    }

    /// Links may lead to folders.
    private func canOpen(_ item: FileItem) -> Bool { item.isFolder || item.kind == .symlink }

    override func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        let item = items[indexPath.row]
        guard let folder = browser.folder?.child(name: item.rawName), canOpen(item) else { return }
        guard item.kind == .symlink, let session = browser.connection?.session else { return open(folder) }
        Task {
            do {
                if try await session.isFolder(folder) { return open(folder) }
            } catch {
                show(error, String(localized: "Couldn't open “\(item.name)”"))
            }
            tableView.deselectRow(at: indexPath, animated: true)
        }
    }
}

struct NamePrompt {
    var title: String
    var action: String
    var name = ""
    /// Whether the extension should be left alone at first.
    var selectsStem = false

    static let newFolder = NamePrompt(
        title: String(localized: "New Folder"), action: String(localized: "Create"), name: "")

    /// What the server gets to see. Names from Apple's keyboards would otherwise not always match those
    /// typed elsewhere.
    static func raw(_ text: String) -> Data? {
        guard !text.isEmpty, text != ".", text != "..", !text.contains("/") else { return nil }
        return Data(text.precomposedStringWithCanonicalMapping.utf8)
    }

    func ask(in controller: UIViewController, then: @escaping (Data) async -> Void) {
        let alert = UIAlertController(title: title, message: nil, preferredStyle: .alert)
        let submit = UIAlertAction(title: action, style: .default) { [weak alert] _ in
            guard let raw = Self.raw(alert?.textFields?.first?.text ?? "") else { return }
            Task { await then(raw) }
        }
        submit.isEnabled = Self.raw(name) != nil && !selectsStem
        alert.addTextField { [name, selectsStem] field in
            field.text = name
            field.placeholder = String(localized: "Name")
            field.autocapitalizationType = .none
            field.autocorrectionType = .no
            field.clearButtonMode = .whileEditing
            field.returnKeyType = .done
            field.addAction(
                UIAction { [weak field] _ in
                    let text = field?.text ?? ""
                    submit.isEnabled = Self.raw(text) != nil && !(selectsStem && text == name)
                }, for: .editingChanged)
        }
        alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
        alert.addAction(submit)
        alert.preferredAction = submit
        controller.topmost.present(alert, animated: true) { [name, selectsStem] in
            guard let field = alert.textFields?.first else { return }
            let stem = selectsStem ? (name as NSString).deletingPathExtension : name
            guard let end = field.position(from: field.beginningOfDocument, offset: stem.utf16.count) else { return }
            field.selectedTextRange = field.textRange(from: field.beginningOfDocument, to: end)
        }
    }
}
