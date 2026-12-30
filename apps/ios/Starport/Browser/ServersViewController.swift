import StarportCore
import SwiftUI
import UIKit

/// The servers that were saved, with the folders that are pinned there, and those that are in use although they
/// were not saved.
final class ServersViewController: UICollectionViewController, Commands {
    private enum Section: Int, CaseIterable {
        case saved, others

        var title: String {
            switch self {
            case .saved: String(localized: "Servers")
            case .others: String(localized: "Not Saved")
            }
        }
    }

    /// A server, or one of its folders if that is pinned.
    nonisolated struct Row: Hashable, Sendable {
        let server: SavedServer.ID
        var folder: RemotePath?
    }

    /// Without a folder, wherever the server starts.
    var onOpen: (SavedServer, RemotePath?) -> Void = { _, _ in }
    /// The folder that is shown next to this, whether it is pinned or not.
    var selected: Row? { didSet { showSelection() } }

    private let app: AppContext
    private let observers = Observers()
    private var transfers: TransfersButton?
    private var source: UICollectionViewDiffableDataSource<Section, Row>!

    init(app: AppContext) {
        self.app = app
        super.init(collectionViewLayout: UICollectionViewFlowLayout())
        title = "Starport"
        clearsSelectionOnViewWillAppear = false
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        collectionView.collectionViewLayout = makeLayout()
        let cell = UICollectionView.CellRegistration<UICollectionViewListCell, Row> { [weak self] in
            self?.fill($0, with: $2)
        }
        source = .init(collectionView: collectionView) { $0.dequeueConfiguredReusableCell(using: cell, for: $1, item: $2) }
        let header = UICollectionView.SupplementaryRegistration<UICollectionViewListCell>(
            elementKind: UICollectionView.elementKindSectionHeader
        ) { [weak self] header, _, index in
            let title = self?.source.sectionIdentifier(for: index.section)?.title
            if #available(iOS 18, *) {
                var content = UIListContentConfiguration.header()
                content.text = title
                header.contentConfiguration = content
            } else {
                // Does not adopt the style of the list by itself there, which changes with the size of the window.
                header.configurationUpdateHandler = { [weak self] header, _ in
                    let isSidebar = self?.splitViewController?.isCollapsed == false
                    var content: UIListContentConfiguration = isSidebar ? .sidebarHeader() : .groupedHeader()
                    content.text = title
                    (header as? UICollectionViewListCell)?.contentConfiguration = content
                }
            }
        }
        source.supplementaryViewProvider = {
            $0.dequeueConfiguredReusableSupplementary(using: header, for: $2)
        }
        collectionView.dragDelegate = self
        collectionView.dropDelegate = self
        collectionView.dragInteractionEnabled = true

        let add = UIAction(
            title: String(localized: "Connect to Server…"), image: UIImage(systemName: "plus")
        ) { [weak self] _ in
            self?.connectToServer()
        }
        let settings = UIAction(
            title: String(localized: "Settings"), image: UIImage(systemName: "gearshape")
        ) { [weak self] _ in
            self?.showSettings()
        }
        let transfers = TransfersButton(app: app) { [weak self] in self }
        navigationItem.rightBarButtonItems = [UIBarButtonItem(primaryAction: add).iconOnly, transfers]
        self.transfers = transfers
        navigationItem.leftBarButtonItem = UIBarButtonItem(primaryAction: settings).iconOnly

        for (name, object) in [
            (ServerList.didChange, app.servers), (Connections.didChange, app.connections),
            (Connection.didChangeState, nil),
        ] as [(Notification.Name, AnyObject?)] {
            observers.observe(name, from: object) { [weak self] _ in self?.reload() }
        }
        registerForTraitChanges([UITraitHorizontalSizeClass.self]) { (self: Self, _) in
            self.collectionView.collectionViewLayout.invalidateLayout()
            self.reload()
        }
        reload()
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        showSelection()
    }

    private func makeLayout() -> UICollectionViewLayout {
        UICollectionViewCompositionalLayout { [weak self] index, environment in
            // On a phone, this is not a sidebar but the first page.
            let isSidebar = self?.splitViewController?.isCollapsed == false
            var list = UICollectionLayoutListConfiguration(appearance: isSidebar ? .sidebar : .insetGrouped)
            let hasOthers = self?.source.snapshot().sectionIdentifiers.contains(.others) ?? false
            list.headerMode = hasOthers || isSidebar ? .supplementary : .none
            list.trailingSwipeActionsConfigurationProvider = { self?.swipeActions(at: $0) }
            return .list(using: list, layoutEnvironment: environment)
        }
    }

    // MARK: Rows

    private var others: [SavedServer] {
        app.connections.all.map(\.server).filter { app.servers[$0.id] == nil }
    }

    func server(_ id: SavedServer.ID) -> SavedServer? { app.servers[id] ?? app.connections[id]?.server }

    private func reload() {
        var snapshot = NSDiffableDataSourceSnapshot<Section, Row>()
        if !app.servers.servers.isEmpty {
            snapshot.appendSections([.saved])
            snapshot.appendItems(
                app.servers.servers.flatMap { server in
                    [Row(server: server.id)] + app.servers.pinned(on: server.id).map { Row(server: server.id, folder: $0) }
                })
        }
        if !others.isEmpty {
            snapshot.appendSections([.others])
            snapshot.appendItems(others.map { Row(server: $0.id) })
        }
        let known = Set(source.snapshot().itemIdentifiers)
        snapshot.reconfigureItems(snapshot.itemIdentifiers.filter(known.contains))
        source.apply(snapshot, animatingDifferences: view.window != nil) { [weak self] in self?.showSelection() }
        // Next to this, there is more room for it.
        let isAlone = splitViewController?.isCollapsed != false
        contentUnavailableConfiguration = snapshot.itemIdentifiers.isEmpty && isAlone
            ? UIContentUnavailableConfiguration.welcome { [weak self] in self?.connectToServer() } : nil
    }

    private func fill(_ cell: UICollectionViewListCell, with row: Row) {
        let id = row.server
        guard let server = server(id) else { return }
        cell.indentationLevel = row.folder == nil ? 0 : 1
        if let folder = row.folder {
            var content = UIListContentConfiguration.cell()
            content.text = folder.displayName
            content.textProperties.numberOfLines = 1
            content.image = UIImage(systemName: "folder")
            content.imageProperties.reservedLayoutSize = CGSize(width: 32, height: 0)
            cell.contentConfiguration = content
            cell.accessories = []
            cell.accessibilityValue = String(localized: "On \(server.title)")
            return
        }
        let connection = app.connections[id]
        let isInUse = connection?.isEstablished == true
        var content = UIListContentConfiguration.subtitleCell()
        content.text = server.title
        content.secondaryText = server.title == server.subtitle ? server.kind.title : server.subtitle
        content.textProperties.numberOfLines = 1
        content.secondaryTextProperties.numberOfLines = 1
        content.secondaryTextProperties.lineBreakMode = .byTruncatingMiddle
        content.secondaryTextProperties.color = .secondaryLabel
        content.image = UIImage(systemName: server.symbol)
        content.imageProperties.tintColor = server.chosenColor?.color
        content.imageProperties.reservedLayoutSize = CGSize(width: 32, height: 0)
        cell.contentConfiguration = content
        cell.accessories = []
        if isInUse {
            let eject = UIButton(primaryAction: UIAction(image: UIImage(systemName: "eject.fill")) { [weak self] _ in
                self?.disconnect(id)
            })
            eject.accessibilityLabel = String(localized: "Disconnect from \(server.title)")
            eject.configuration?.preferredSymbolConfigurationForImage = .init(textStyle: .footnote)
            eject.tintColor = .secondaryLabel
            cell.accessories = [.customView(configuration: .init(customView: eject, placement: .trailing()))]
        }
        cell.accessibilityValue = isInUse ? String(localized: "Connected") : nil
    }

    private func showSelection() {
        guard isViewLoaded, source != nil else { return }
        // What is next to this has that button too.
        transfers?.isWanted = splitViewController?.isCollapsed != false || selected == nil
        // On a phone, nothing is next to this.
        let index = splitViewController?.isCollapsed == true
            ? nil : selected.flatMap { source.indexPath(for: $0) ?? source.indexPath(for: Row(server: $0.server)) }
        guard collectionView.indexPathsForSelectedItems != index.map({ [$0] }) ?? [] else { return }
        collectionView.selectItem(at: index, animated: false, scrollPosition: [])
    }

    override func collectionView(_ collectionView: UICollectionView, didSelectItemAt indexPath: IndexPath) {
        guard let row = source.itemIdentifier(for: indexPath), let server = server(row.server) else { return }
        onOpen(server, row.folder)
    }

    // MARK: What can be done

    override func collectionView(
        _ collectionView: UICollectionView, contextMenuConfigurationForItemsAt indexPaths: [IndexPath], point: CGPoint
    ) -> UIContextMenuConfiguration? {
        guard let row = indexPaths.first.flatMap(source.itemIdentifier), let server = server(row.server) else {
            return nil
        }
        return UIContextMenuConfiguration(actionProvider: { [weak self] _ in
            if let folder = row.folder { self?.menu(for: folder, on: server) } else { self?.menu(for: server) }
        })
    }

    /// Empty where there can only be one window.
    private func openInNewWindow(_ server: SavedServer, _ folders: [RemotePath] = []) -> [UIMenuElement] {
        guard UIApplication.shared.supportsMultipleScenes else { return [] }
        return [
            UIWindowScene.ActivationAction { _ in .init(userActivity: MainViewController.activity(server, folders)) }
        ]
    }

    private func copyAddress(of folder: RemotePath? = nil, on server: SavedServer) -> UIAction {
        UIAction(title: String(localized: "Copy Address"), image: UIImage(systemName: "doc.on.doc")) { _ in
            UIPasteboard.general.string = server.address(of: folder)
        }
    }

    private func menu(for folder: RemotePath, on server: SavedServer) -> UIMenu {
        let unpin = UIAction(title: String(localized: "Unpin"), image: UIImage(systemName: "pin.slash")) { [app] _ in
            app.servers.unpin([folder], on: server.id)
        }
        return UIMenu(children: [
            UIMenu(options: .displayInline, children: openInNewWindow(server, [folder])),
            UIMenu(options: .displayInline, children: [copyAddress(of: folder, on: server), unpin]),
        ])
    }

    private func menu(for server: SavedServer) -> UIMenu {
        let isSaved = app.servers[server.id] != nil
        var first = openInNewWindow(server)
        if app.connections[server.id] != nil {
            first.append(
                UIAction(title: String(localized: "Disconnect"), image: UIImage(systemName: "eject")) { [weak self] _ in
                    self?.disconnect(server.id)
                })
        }
        let edit = UIAction(
            title: isSaved ? String(localized: "Edit…") : String(localized: "Save…"),
            image: UIImage(systemName: isSaved ? "pencil" : "plus")
        ) { [weak self] _ in self?.edit(server) }
        var last: [UIMenuElement] = [copyAddress(on: server), edit]
        if isSaved {
            last.append(
                UIAction(
                    title: String(localized: "Remove…"), image: UIImage(systemName: "trash"), attributes: .destructive
                ) {
                    [weak self] _ in self?.delete(server)
                })
        }
        return UIMenu(children: [
            UIMenu(options: .displayInline, children: first), UIMenu(options: .displayInline, children: last),
        ])
    }

    private func swipeActions(at index: IndexPath) -> UISwipeActionsConfiguration? {
        guard let row = source.itemIdentifier(for: index), let server = app.servers[row.server] else { return nil }
        if let folder = row.folder {
            let unpin = UIContextualAction(style: .normal, title: String(localized: "Unpin")) { [app] _, _, done in
                app.servers.unpin([folder], on: server.id)
                done(true)
            }
            unpin.image = UIImage(systemName: "pin.slash")
            return UISwipeActionsConfiguration(actions: [unpin])
        }
        let delete = UIContextualAction(
            style: .destructive, title: String(localized: "Remove")
        ) { [weak self] _, _, done in
            self?.delete(server)
            done(false)
        }
        delete.image = UIImage(systemName: "trash")
        let edit = UIContextualAction(style: .normal, title: String(localized: "Edit")) { [weak self] _, _, done in
            self?.edit(server)
            done(true)
        }
        edit.image = UIImage(systemName: "pencil")
        let actions = UISwipeActionsConfiguration(actions: [delete, edit])
        actions.performsFirstActionWithFullSwipe = false
        return actions
    }

    func connectToServer() {
        presentForm(for: nil, isNew: true)
    }

    /// Asks first, with what is known about the server filled in. This may be off the screen, unlike `presenter`.
    func connect(to server: SavedServer, from presenter: UIViewController) {
        presentForm(for: server, isNew: true, from: presenter)
    }

    private func edit(_ server: SavedServer) {
        presentForm(for: server, isNew: false)
    }

    private func presentForm(for server: SavedServer?, isNew: Bool, from presenter: UIViewController? = nil) {
        let isSaved = server.map { app.servers[$0.id] != nil } ?? false
        let form = ServerForm(server, isNew: isNew, isSaved: isSaved, keys: app.keys, servers: app.servers) {
            [weak self] server, isKept in self?.finish(server, isKept: isKept, isNew: self?.server(server.id) == nil)
        }
        (presenter ?? self).topmost.present(UIHostingController(rootView: form), animated: true)
    }

    private func finish(_ server: SavedServer, isKept: Bool, isNew: Bool) {
        Task {
            do {
                if isKept {
                    guard await acceptsLeavingFiles(server),
                        try await app.servers.mayChange(server.id, to: server, asking: app.dialogs)
                    else {
                        // With what was entered, which may have been a lot.
                        return presentForm(for: server, isNew: false)
                    }
                    try app.servers.save(server)
                }
                if isNew { onOpen(server, nil) }
            } catch {
                show(error, String(localized: "Couldn't save the server"))
            }
        }
    }

    /// The Files app cannot ask who is there. So a server that needs that disappears from it, and what is still to
    /// be uploaded from there gets stuck. Asks whether that is fine.
    private func acceptsLeavingFiles(_ server: SavedServer) async -> Bool {
        guard server.isGuarded, app.servers[server.id]?.isGuarded == false,
            await FilesIntegration.outstandingWork(for: server) != .none
        else { return true }
        return await withCheckedContinuation { continuation in
            let alert = UIAlertController(
                title: String(localized: "Changes may still be uploading"),
                message: String(
                    localized: "Changes to “\(server.title)” from the Files app that haven’t been uploaded yet will wait until you turn this off again."),
                preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel) { _ in
                continuation.resume(returning: false)
            })
            alert.addAction(UIAlertAction(title: String(localized: "Turn On Anyway"), style: .default) { _ in
                continuation.resume(returning: true)
            })
            topmost.present(alert, animated: true)
        }
    }

    private func disconnect(_ id: SavedServer.ID) {
        guard let connection = app.connections[id] else { return }
        let active = app.transfers.active.filter { $0.involves(connection) }
        guard !active.isEmpty else { return app.connections.close(connection) }
        let waiting = active.count(where: \.isQueued)
        let ending = active.count - waiting
        var consequences: [String] = []
        if waiting > 0 {
            consequences.append(String(localized: "\(waiting) active transfers will wait until you connect again."))
        }
        if ending > 0 { consequences.append(String(localized: "\(ending) active transfers will stop.")) }
        let alert = UIAlertController(
            title: String(localized: "Disconnect from “\(connection.server.title)”?"),
            message: consequences.joined(separator: " "), preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
        alert.addAction(
            UIAlertAction(
                title: String(localized: "Disconnect"), style: .destructive
            ) { [app] _ in app.connections.close(connection) })
        topmost.present(alert, animated: true)
    }

    private func delete(_ server: SavedServer) {
        Task {
            let work = await FilesIntegration.outstandingWork(for: server)
            let message = switch work {
            case .none:
                String(localized: "Files on the server won’t change.")
            case .files(let names, let hasMore):
                if hasMore {
                    String(localized: "You’ll lose pending changes to \(names.count) or more files.")
                } else if names.count == 1 {
                    String(localized: "You’ll lose pending changes to “\(names[0])”.")
                } else {
                    String(localized: "You’ll lose pending changes to \(names.count) files.")
                }
            case .unverified:
                String(localized: "Any changes still waiting to upload will be lost.")
            }
            let alert = UIAlertController(
                title: String(localized: "Remove “\(server.title)”?"), message: message, preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
            alert.addAction(
                UIAlertAction(title: String(localized: "Remove"), style: .destructive) { [self] _ in
                    remove(server)
                })
            topmost.present(alert, animated: true)
        }
    }

    private func remove(_ server: SavedServer) {
        Task {
            do {
                guard try await app.servers.mayChange(server.id, to: nil, asking: app.dialogs) else { return }
                app.connections[server.id].map(app.connections.close)
                try app.servers.remove(server.id)
            } catch {
                show(error, String(localized: "Couldn't remove the server"))
            }
        }
    }

    private func showSettings() {
        topmost.present(UIHostingController(rootView: SettingsView(app: app)), animated: true)
    }
}

// MARK: Rearranging

extension ServersViewController: UICollectionViewDragDelegate, UICollectionViewDropDelegate {
    /// Only what is saved has a place of its own, and pinned folders stay with their server.
    func collectionView(
        _ collectionView: UICollectionView, itemsForBeginning session: any UIDragSession, at indexPath: IndexPath
    ) -> [UIDragItem] {
        guard let row = source.itemIdentifier(for: indexPath), row.folder == nil, app.servers[row.server] != nil else {
            return []
        }
        // There is nothing in it for other apps.
        let item = UIDragItem(itemProvider: NSItemProvider())
        item.localObject = row
        return [item]
    }

    private func draggedServer(_ session: any UIDropSession) -> SavedServer.ID? {
        (session.localDragSession?.items.first?.localObject as? Row).flatMap { app.servers[$0.server] }?.id
    }

    func collectionView(_ collectionView: UICollectionView, canHandle session: any UIDropSession) -> Bool {
        draggedServer(session) != nil
    }

    func collectionView(
        _ collectionView: UICollectionView, dropSessionDidUpdate session: any UIDropSession,
        withDestinationIndexPath destination: IndexPath?
    ) -> UICollectionViewDropProposal {
        guard draggedServer(session) != nil else { return UICollectionViewDropProposal(operation: .cancel) }
        // Those that are not saved are in a section of their own.
        guard destination?.section ?? 0 == 0 else { return UICollectionViewDropProposal(operation: .forbidden) }
        return UICollectionViewDropProposal(operation: .move, intent: .insertAtDestinationIndexPath)
    }

    func collectionView(
        _ collectionView: UICollectionView, performDropWith coordinator: any UICollectionViewDropCoordinator
    ) {
        guard let id = draggedServer(coordinator.session) else { return }
        move(id, to: coordinator.destinationIndexPath)
        if let item = coordinator.items.first, let place = source.indexPath(for: Row(server: id)) {
            coordinator.drop(item.dragItem, toItemAt: place)
        }
    }

    /// Without a destination, to the end. Between a server and its folders is the same as below those.
    func move(_ id: SavedServer.ID, to destination: IndexPath?) {
        // The place is the one that the row has once it is no longer where it was.
        let others = source.snapshot().itemIdentifiers(inSection: .saved).filter { $0 != Row(server: id) }
        let above = others.prefix(destination?.item ?? others.count)
        do { try app.servers.move(id, to: above.count { $0.folder == nil }) } catch {
            show(error, String(localized: "Couldn't save the server"))
        }
    }
}

extension UIBarButtonItem {
    /// The title is only for those who cannot see the icon.
    var iconOnly: Self {
        accessibilityLabel = title
        title = nil
        return self
    }
}

extension SavedServer.Kind {
    var title: String {
        switch self {
        case .sftp: "SFTP"
        case .ftpTLS, .ftpImplicitTLS: String(localized: "FTP with TLS")
        case .ftpUnencrypted: "FTP"
        case .s3, .s3Unencrypted: "S3"
        case .smb, .smbUnencrypted: "SMB"
        case .nfs: "NFS"
        case .webDAV, .webDAVUnencrypted: "WebDAV"
        }
    }
}

extension UIContentUnavailableConfiguration {
    /// For those who have no servers yet.
    static func welcome(connect: @escaping () -> Void) -> Self {
        var content = empty()
        content.image = UIImage(systemName: "server.rack")
        content.text = String(localized: "Welcome to Starport")
        content.button = .borderedProminent()
        content.button.title = String(localized: "Connect to Server…")
        content.buttonProperties.primaryAction = UIAction { _ in connect() }
        return content
    }
}
