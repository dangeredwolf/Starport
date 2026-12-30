import StarportCore
import UIKit

/// The files in one folder. Folders in it open on top.
final class FolderViewController: UICollectionViewController, Commands {
    let app: AppContext
    let server: SavedServer
    let browser: Browser
    /// What was asked for. Without it, the server decides.
    let start: RemotePath?
    private let initialSelect: Data?
    private weak var inheritedSudo: Connection?
    /// While the user is being asked whether to enter sudo mode.
    var entering: Task<Connection, any Error>?
    private weak var trail: UINavigationController?
    private weak var displayedConnection: Connection?

    /// Distinguishes rows that share a name on S3 (e.g. an object and a prefix).
    nonisolated struct RowID: Hashable, Sendable {
        let name: Data
        let kind: EntryKind
        /// A search may find several with the same name.
        let path: RemotePath?

        init(_ item: FileItem) {
            name = item.rawName
            kind = item.kind
            path = item.path
        }
    }

    private var all: [FileItem] = []
    /// What is on the screen, by its raw name and kind.
    private(set) var shown: [RowID: FileItem] = [:]
    private(set) var source: UICollectionViewDiffableDataSource<Int, RowID>!
    private let observers = Observers()
    private var arranging: Task<Void, Never>?
    private var arrangement = 0
    private var refreshed = ContinuousClock.now
    private var wasWide = false
    lazy var recent = RecentFiles(app: app)

    private let search = UISearchController()
    /// What to look for, here and in all folders below.
    private var sought = ""
    private var looking: Search?
    private var following: Task<Void, Never>?
    /// What there is of it so far. The files that go with it take the place of `all`.
    private(set) var searchState: SearchState?
    private var found: [FileItem]?
    /// At the top of what was found.
    private var warning: String?
    private lazy var share = button("Share", "square.and.arrow.up", #selector(shareSelection))
    private lazy var download = button("Download", "arrow.down.circle", #selector(downloadSelection))
    private lazy var move = button("Move", "folder", #selector(moveSelection))
    private lazy var delete = button("Delete", "trash", #selector(deleteSelection))

    /// Without a folder, starts where the server says.
    init(app: AppContext, server: SavedServer, folder: RemotePath?, select: Data? = nil) {
        self.app = app
        self.server = server
        start = folder
        initialSelect = select
        browser = Browser(app: app)
        super.init(collectionViewLayout: UICollectionViewFlowLayout())
        title = Self.title(folder, server)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private static func title(_ folder: RemotePath?, _ server: SavedServer) -> String {
        guard let folder, folder != .root else { return server.title }
        return folder.displayName
    }

    var folder: RemotePath? { browser.folder }
    /// Nothing can be changed before there is something to see.
    var connection: Connection? {
        if case .ready = browser.state { browser.connection } else { nil }
    }
    var isSearching: Bool { !sought.isEmpty }
    /// To the folder that is shown. It is not while searching, so nobody could tell where things go.
    var canAdd: Bool {
        guard let connection, let folder, !isSearching else { return false }
        return !connection.isTopList(folder)
    }

    /// Wherever they are, which can be anywhere after a search.
    func canChange(_ items: [FileItem]) -> Bool {
        guard let connection else { return false }
        return items.compactMap(path).allSatisfy { !connection.isTopList($0.parent()) }
    }

    /// Not every server has them.
    var canEditPermissions: Bool { connection != nil && server.kind.hasPermissions }

    private func button(_ title: LocalizedStringResource, _ symbol: String, _ action: Selector) -> UIBarButtonItem {
        let button = UIBarButtonItem(image: UIImage(systemName: symbol), style: .plain, target: self, action: action)
        button.accessibilityLabel = String(localized: title)
        return button
    }

    // MARK: Setting up

    deinit { following?.cancel() }

    override func viewDidLoad() {
        super.viewDidLoad()
        collectionView.backgroundColor = .systemBackground
        collectionView.collectionViewLayout = makeLayout()
        collectionView.allowsMultipleSelectionDuringEditing = true
        collectionView.allowsFocus = true
        collectionView.selectionFollowsFocus = true
        collectionView.dragDelegate = self
        collectionView.dropDelegate = self
        collectionView.keyboardDismissMode = .onDrag
        setUpSource()

        collectionView.refreshControl = UIRefreshControl(
            frame: .zero, primaryAction: UIAction { [weak self] _ in self?.refreshFolder() })
        search.searchResultsUpdater = self
        search.obscuresBackgroundDuringPresentation = false
        search.searchBar.placeholder = String(localized: "Search")
        search.searchBar.autocapitalizationType = .none
        navigationItem.searchController = search
        navigationItem.preferredSearchBarPlacement = .automatic
        navigationItem.largeTitleDisplayMode = .never
        navigationItem.titleMenuProvider = { [weak self] _ in self?.pathMenu }
        toolbarItems = [share, .flexibleSpace(), download, .flexibleSpace(), move, .flexibleSpace(), delete]

        browser.onChange = { [weak self] in self?.update() }
        browser.onContents = { [weak self] items, select in
            self?.all = items
            self?.refreshed = .now
            await self?.arrange(select: select)
        }
        observers.observe(Preferences.didChange) { [weak self] _ in
            guard let self else { return }
            collectionView.setCollectionViewLayout(makeLayout(), animated: false)
            updateButtons()
            rearrange(isReset: true)
            if looking != nil { look(isNew: false) }
        }
        observers.observe(UIApplication.willEnterForegroundNotification) { [weak self] _ in
            if self?.viewIfLoaded?.window != nil { self?.refreshIfOld() }
        }
        updateButtons()
        update()
    }

    private func setUpSource() {
        let row = UICollectionView.CellRegistration<FileListCell, RowID> { [weak self] cell, _, id in
            guard let self, let item = shown[id] else { return }
            cell.show(item, isWide: isWide)
        }
        let icon = UICollectionView.CellRegistration<FileIconCell, RowID> { [weak self] cell, _, id in
            if let item = self?.shown[id] { cell.show(item) }
        }
        source = .init(collectionView: collectionView) { list, index, id in
            Preferences.showsIcons
                ? list.dequeueConfiguredReusableCell(using: icon, for: index, item: id)
                : list.dequeueConfiguredReusableCell(using: row, for: index, item: id)
        }
        let header = UICollectionView.SupplementaryRegistration<ColumnHeader>(
            elementKind: UICollectionView.elementKindSectionHeader
        ) { header, _, _ in header.show(Preferences.order) }
        let warning = UICollectionView.SupplementaryRegistration<WarningCell>(
            elementKind: WarningCell.kind
        ) { [weak self] cell, _, _ in self?.show(in: cell) }
        source.supplementaryViewProvider = { list, kind, index in
            kind == WarningCell.kind
                ? list.dequeueConfiguredReusableSupplementary(using: warning, for: index)
                : list.dequeueConfiguredReusableSupplementary(using: header, for: index)
        }
    }

    /// Part of the list may be behind the sidebar.
    private var isWide: Bool {
        collectionView.bounds.inset(by: collectionView.safeAreaInsets).width >= Columns.threshold
    }

    private func makeLayout() -> UICollectionViewLayout {
        let configuration = UICollectionViewCompositionalLayoutConfiguration()
        if warning != nil {
            configuration.boundarySupplementaryItems = [
                NSCollectionLayoutBoundarySupplementaryItem(
                    layoutSize: .init(widthDimension: .fractionalWidth(1), heightDimension: .estimated(52)),
                    elementKind: WarningCell.kind, alignment: .top)
            ]
        }
        guard Preferences.showsIcons else {
            return UICollectionViewCompositionalLayout(sectionProvider: { [weak self] _, environment in
                var list = UICollectionLayoutListConfiguration(appearance: .plain)
                list.headerMode = self?.isWide == true ? .supplementary : .none
                list.trailingSwipeActionsConfigurationProvider = { self?.swipeActions(at: $0) }
                return .list(using: list, layoutEnvironment: environment)
            }, configuration: configuration)
        }
        return UICollectionViewCompositionalLayout(sectionProvider: { _, environment in
            let width = environment.container.effectiveContentSize.width
            let isLarge = environment.traitCollection.preferredContentSizeCategory.isAccessibilityCategory
            let count = max(2, Int(width / (isLarge ? 160 : 116)))
            let item = NSCollectionLayoutItem(
                layoutSize: .init(
                    widthDimension: .fractionalWidth(1 / CGFloat(count)), heightDimension: .fractionalHeight(1)))
            item.contentInsets = .init(top: 0, leading: 5, bottom: 0, trailing: 5)
            let group = NSCollectionLayoutGroup.horizontal(
                layoutSize: .init(
                    widthDimension: .fractionalWidth(1), heightDimension: .absolute(isLarge ? 200 : 142)),
                repeatingSubitem: item, count: count)
            let section = NSCollectionLayoutSection(group: group)
            section.interGroupSpacing = 12
            section.contentInsets = .init(top: 12, leading: 11, bottom: 12, trailing: 11)
            return section
        }, configuration: configuration)
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        trail = navigationController
        // Those behind the back button wait until they are looked at.
        if browser.location == nil {
            browser.open(server, folder: start, select: initialSelect)
            if let inheritedSudo, !inheritedSudo.isClosed { browser.enterSudo(inheritedSudo) }
        } else if browser.connection?.isClosed == true {
            browser.exitSudo()
        } else {
            refreshIfOld()
        }
        navigationController?.setToolbarHidden(!isEditing, animated: animated)
    }

    override func didMove(toParent parent: UIViewController?) {
        super.didMove(toParent: parent)
        if parent == nil { stopLooking() }
        guard parent == nil, let elevated = browser.connection, elevated.ordinary != nil else { return }
        // Going back is no reason to leave sudo mode, unless there is nobody left who is in it.
        if !Self.folders(in: trail).contains(where: { $0 !== self && $0.browser.connection === elevated }) {
            browser.exitSudo(reload: false, stopsTransfers: false)
        }
    }

    private static func folders(in trail: UINavigationController?) -> [FolderViewController] {
        trail?.viewControllers.compactMap { $0 as? FolderViewController } ?? []
    }

    /// The folders that lead here are in sudo mode from now on as well.
    func shareSudo() {
        guard let elevated = browser.connection, let ordinary = elevated.ordinary else { return }
        for other in Self.folders(in: navigationController) where other.browser.connection === ordinary {
            other.browser.enterSudo(elevated)
        }
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        becomeFirstResponder()
        view.window?.windowScene?.title = title
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        guard isWide != wasWide else { return }
        wasWide = isWide
        collectionView.collectionViewLayout.invalidateLayout()
        var snapshot = source.snapshot()
        snapshot.reconfigureItems(snapshot.itemIdentifiers)
        source.apply(snapshot, animatingDifferences: false)
    }

    /// Others may have changed something since.
    private func refreshIfOld() {
        if case .ready = browser.state, !browser.isLoading, .now - refreshed > .seconds(15) { browser.refresh() }
    }

    // MARK: State

    private func update() {
        if case .ready = browser.state, let ordinary = browser.connection?.ordinary, ordinary === displayedConnection {
            // The same files, as root sees them. Only what was refused before is left to look into.
            displayedConnection = browser.connection
            if let connection { looking?.goOn(session: connection.session) }
        } else if displayedConnection !== browser.connection {
            displayedConnection = browser.connection
            arranging?.cancel()
            // Something else may be in reach now, so this starts over once there is something to see.
            stopLooking()
            all = []
            shown = [:]
            source.applySnapshotUsingReloadData(NSDiffableDataSourceSnapshot<Int, RowID>())
            recent = RecentFiles(app: app)
        }
        navigationItem.prompt = browser.connection?.ordinary == nil ? nil : String(localized: "Sudo mode")
        title = Self.title(browser.folder ?? start, server)
        if !browser.isLoading { collectionView.refreshControl?.endRefreshing() }
        if isSearching, looking == nil, connection != nil { look(isNew: true) }
        updateContent()
        updateButtons()
    }

    private func updateContent() {
        updateWarning()
        switch browser.state {
        case .ready:
            if !shown.isEmpty {
                contentUnavailableConfiguration = nil
            } else if isSearching {
                if searchState?.isRunning == false { showNothingFound() } else { showSearching() }
            } else {
                var content = UIContentUnavailableConfiguration.emptyFolder
                let hidden = all.count
                if hidden > 0 {
                    content.secondaryText = String(localized: "There are \(hidden) hidden files.")
                }
                contentUnavailableConfiguration = content
            }
        case .empty, .loading:
            showLoading()
        case .failed(let error):
            var content = UIContentUnavailableConfiguration.failure(error, server: server) {
                [weak self] in self?.browser.reload()
            }
            if let error = error as? StarportError, error.kind == .permissionDenied,
                browser.connection?.canElevate == true
            {
                content.secondaryButton = .plain()
                content.secondaryButton.title = String(localized: "Enter Sudo Mode…")
                content.secondaryButtonProperties.primaryAction = UIAction { [weak self] _ in self?.enterSudo() }
            }
            contentUnavailableConfiguration = content
        }
    }

    /// Most folders open at once. Flashing a message in between only makes it feel slower.
    private func showLoading() {
        guard shown.isEmpty else { return }
        contentUnavailableConfiguration = nil
        Task {
            try? await Task.sleep(for: .milliseconds(300))
            guard case .loading = browser.state else { return }
            let browser = browser
            let isConnected = browser.connection?.isEstablished == true
            contentUnavailableConfiguration = UIContentUnavailableConfiguration.loading(
                isConnected ? String(localized: "Opening…") : String(localized: "Connecting to “\(server.title)”…")
            ) { [weak browser] in browser?.stop() }
        }
    }

    // MARK: Searching

    /// Results usually come in at once. What was there before stays until then.
    private func showSearching() {
        Task {
            try? await Task.sleep(for: .milliseconds(300))
            guard connection != nil, isSearching, shown.isEmpty, searchState?.isRunning != false else { return }
            contentUnavailableConfiguration = UIContentUnavailableConfiguration.loading(
                String(localized: "Searching…")
            ) { [weak self] in self?.looking?.stop() }
        }
    }

    private func showNothingFound() {
        var content = UIContentUnavailableConfiguration.search()
        if let text = searchState?.warning {
            content.secondaryText = text
            if let action = warningAction {
                content.button = .plain()
                content.button.title = action.title
                content.buttonProperties.primaryAction = action
            }
        }
        contentUnavailableConfiguration = content
    }

    private func updateWarning() {
        // Without results, it is said where they would be.
        let text = shown.isEmpty || !isSearching ? nil : searchState?.warning
        let isNew = (text == nil) != (warning == nil)
        warning = text
        if isNew {
            collectionView.setCollectionViewLayout(makeLayout(), animated: false)
        } else if text != nil {
            for case let cell as WarningCell in collectionView.visibleSupplementaryViews(ofKind: WarningCell.kind) {
                show(in: cell)
            }
        }
    }

    private func show(in cell: WarningCell) {
        cell.show(warning ?? "", action: warningAction)
    }

    /// What can be done about what the search has left out.
    private var warningAction: UIAction? {
        guard let searchState else { return nil }
        if searchState.problem != nil {
            return UIAction(title: String(localized: "Try Again")) { [weak self] _ in self?.look(isNew: true) }
        }
        guard searchState.wasDenied, browser.connection?.canElevate == true else { return nil }
        return UIAction(title: String(localized: "Enter Sudo Mode…")) { [weak self] _ in
            // The search goes on by itself once it can.
            self?.enterSudo(for: String(localized: "Searching all folders"))
        }
    }

    /// Goes back to showing the folder.
    private func endSearch() {
        search.searchBar.text = ""
        search.isActive = false
        guard isSearching else { return }
        sought = ""
        look(isNew: false)
    }

    private func stopLooking() {
        following?.cancel()
        looking?.end()
        looking = nil
        found = nil
        searchState = nil
    }

    /// Unless it `isNew`, this makes use of what was found before.
    private func look(isNew: Bool) {
        guard isSearching, let folder, let connection else {
            stopLooking()
            rearrange()
            return
        }
        following?.cancel()
        let previous = looking
        let next = connection.session.search(
            folder: folder, text: sought, showsHidden: Preferences.showsHiddenFiles, previous: isNew ? nil : previous)
        looking = next
        previous?.end()
        following = Task { [weak self] in
            var state = next.state()
            // Ends only when there is somebody else to follow, or nobody.
            while !Task.isCancelled {
                await self?.show(state, of: next)
                guard let newer = try? await next.changed(after: state) else { return }
                state = newer
            }
        }
    }

    private func show(_ state: SearchState, of search: Search) async {
        guard looking === search else { return }
        searchState = state
        found = state.hits.map { FileItem($0) }
        rearrange()
        await arranging?.value
    }

    private func rearrange(isReset: Bool = false) {
        arranging?.cancel()
        arranging = Task { await arrange(isReset: isReset) }
    }

    private func arrange(select: Data? = nil, isReset: Bool = false) async {
        arrangement += 1
        let current = arrangement
        let sorted = await Preferences.order.sort(
            (found ?? all).filter { Preferences.showsHiddenFiles || !$0.isHidden })
        // Something newer may have been faster.
        guard !Task.isCancelled, current == arrangement else { return }
        let old = shown
        shown = Dictionary(sorted.map { (RowID($0), $0) }) { first, _ in first }
        // A server that lists the same name and kind twice is broken, but that is no reason to crash.
        var seen: Set<RowID> = []
        let ids = sorted.map(RowID.init).filter { seen.insert($0).inserted }
        var snapshot = NSDiffableDataSourceSnapshot<Int, RowID>()
        snapshot.appendSections([0])
        snapshot.appendItems(ids)
        if isReset {
            await source.applySnapshotUsingReloadData(snapshot)
        } else {
            snapshot.reconfigureItems(ids.filter { old[$0] != nil && old[$0] != shown[$0] })
            await source.apply(snapshot, animatingDifferences: !old.isEmpty && view.window != nil)
        }
        updateContent()
        updateButtons()
        if let select, let id = ids.first(where: { $0.name == select }), let index = source.indexPath(for: id) {
            collectionView.scrollToItem(at: index, at: .centeredVertically, animated: true)
        }
    }

    // MARK: Selection

    override func setEditing(_ editing: Bool, animated: Bool) {
        super.setEditing(editing, animated: animated)
        collectionView.isEditing = editing
        navigationController?.setToolbarHidden(!editing, animated: animated)
        updateButtons()
    }

    /// What an action is about: whatever is selected, or has the keyboard's attention.
    var selection: [FileItem] {
        let indexes = collectionView.indexPathsForSelectedItems ?? []
        return indexes.sorted().compactMap { source.itemIdentifier(for: $0).flatMap { shown[$0] } }
    }

    func path(of item: FileItem) -> RemotePath? { item.path ?? folder?.child(name: item.rawName) }

    private func updateButtons() {
        guard isViewLoaded else { return }
        let selection = selection
        let hasSelection = !selection.isEmpty
        for button in [share, download] { button.isEnabled = hasSelection }
        for button in [move, delete] { button.isEnabled = hasSelection && canChange(selection) }
        if isEditing {
            let done = UIBarButtonItem(
                systemItem: .done, primaryAction: UIAction { [weak self] _ in self?.setEditing(false, animated: true) })
            let isEverything = selection.count == shown.count && hasSelection
            let every = UIAction(
                title: isEverything ? String(localized: "Deselect All") : String(localized: "Select All")
            ) { [weak self] _ in
                self?.select(all: !isEverything)
            }
            navigationItem.rightBarButtonItems = [done]
            navigationItem.leftBarButtonItem = UIBarButtonItem(primaryAction: every)
            title = hasSelection
                ? String(localized: "\(selection.count) selected", comment: "Files and folders")
                : String(localized: "Select Files")
            return
        }
        title = Self.title(browser.folder ?? start, server)
        navigationItem.leftBarButtonItem = nil
        let more = UIBarButtonItem(
            title: String(localized: "More"), image: UIImage(systemName: "ellipsis"),
            menu: UIMenu(children: [
                UIDeferredMenuElement.uncached { [weak self] show in show(self?.moreMenu ?? []) }
            ])
        ).iconOnly
        let add = UIBarButtonItem(
            title: String(localized: "Add"), image: UIImage(systemName: "plus"), menu: addMenu).iconOnly
        add.isEnabled = canAdd
        navigationItem.rightBarButtonItems = [more, add, TransfersButton(app: app) { [weak self] in self }]
    }

    private func select(all: Bool) {
        for index in source.snapshot().itemIdentifiers.compactMap(source.indexPath) {
            if all {
                collectionView.selectItem(at: index, animated: false, scrollPosition: [])
            } else {
                collectionView.deselectItem(at: index, animated: false)
            }
        }
        updateButtons()
    }

    override func selectAll(_ sender: Any?) {
        setEditing(true, animated: true)
        select(all: true)
    }

    override func collectionView(_ collectionView: UICollectionView, didSelectItemAt indexPath: IndexPath) {
        if isEditing { updateButtons() }
    }

    override func collectionView(_ collectionView: UICollectionView, didDeselectItemAt indexPath: IndexPath) {
        if isEditing { updateButtons() }
    }

    override func collectionView(
        _ collectionView: UICollectionView, shouldBeginMultipleSelectionInteractionAt indexPath: IndexPath
    ) -> Bool { true }

    override func collectionView(
        _ collectionView: UICollectionView, didBeginMultipleSelectionInteractionAt indexPath: IndexPath
    ) { setEditing(true, animated: true) }

    override func collectionView(
        _ collectionView: UICollectionView, performPrimaryActionForItemAt indexPath: IndexPath
    ) {
        guard let item = source.itemIdentifier(for: indexPath).flatMap({ shown[$0] }) else { return }
        open(item)
    }

    // MARK: Menus

    private var pathMenu: UIMenu {
        let above = (folder?.ancestry ?? []).dropLast().reversed()
        let server = app.servers[self.server.id] ?? self.server
        let icon = server.chosenColor?.image(server.symbol) ?? UIImage(systemName: server.symbol)
        let places = above.map { folder in
            UIAction(
                title: folder == .root ? server.title : folder.displayName,
                image: folder == .root ? icon : UIImage(systemName: "folder")
            ) { [weak self] _ in self?.go(to: folder) }
        }
        let copy = UIAction(
            title: String(localized: "Copy Path"), image: UIImage(systemName: "doc.on.doc")
        ) { [weak self] _ in
            UIPasteboard.general.string = self?.folder?.text
        }
        return UIMenu(children: [
            UIMenu(options: .displayInline, children: Array(places)), UIMenu(options: .displayInline, children: [copy]),
        ])
    }

    /// Back to where this folder was opened from, if that is where it leads.
    private func go(to folder: RemotePath) {
        guard let navigationController else { return }
        let open = navigationController.viewControllers.last {
            ($0 as? FolderViewController)?.folder == folder
        }
        if let open {
            navigationController.popToViewController(open, animated: true)
        } else {
            push(folder)
        }
    }

    private var addMenu: UIMenu {
        var create = [
            action("New Folder…", "folder.badge.plus") { $0.newFolder() },
            action("New Text File…", "doc.badge.plus") { $0.newTextFile() },
        ]
        if connection?.session.supportsSymlinks() == true {
            create.append(action("New Symbolic Link…", "link") { $0.newSymlink() })
        }
        // There cannot be one in another.
        if browser.openVault == nil {
            create.append(action("New Vault…", "lock.doc") { $0.newVault() })
        }
        return UIMenu(children: [
            UIMenu(options: .displayInline, children: create),
            UIMenu(options: .displayInline, children: [
                action("Upload Files…", "arrow.up.doc") { $0.uploadFiles() },
                action("Upload Photos…", "photo.badge.arrow.down") { $0.uploadPhotos() },
            ]),
        ])
    }

    private var moreMenu: [UIMenuElement] {
        let order = Preferences.order
        let sorting = FileOrder.Key.offered.map { key in
            let isMain = key == order.key
            return UIAction(
                title: key.title, image: isMain ? UIImage(systemName: order.ascending ? "chevron.up" : "chevron.down") : nil,
                state: isMain ? .on : .off
            ) { _ in Preferences.sort(by: key) }
        }
        let views = [
            (String(localized: "List"), "list.bullet", false), (String(localized: "Icons"), "square.grid.2x2", true),
        ].map { title, symbol, value in
            UIAction(
                title: title, image: UIImage(systemName: symbol), state: Preferences.showsIcons == value ? .on : .off
            ) { _ in Preferences.showsIcons = value }
        }
        let hidden = action("Show Hidden Files", "eye") { $0.toggleHiddenFiles() }
        hidden.state = Preferences.showsHiddenFiles ? .on : .off
        let select = action("Select", "checkmark.circle") { $0.setEditing(true, animated: true) }
        select.attributes = shown.isEmpty ? .disabled : []
        // Not before there is something to see, as it may not exist.
        let pin = connection == nil ? nil : folder.map(pinAction)
        var choices: [UIMenuElement] = []
        if browser.connection?.ordinary != nil {
            choices.append(action("Exit Sudo Mode", "shield.fill") { $0.browser.exitSudo(stopsTransfers: false) })
        } else if browser.connection?.offersSudo == true {
            choices.append(action("Enter Sudo Mode…", "shield") { $0.enterSudo() })
        }
        if browser.openVault != nil {
            choices.append(action("Lock Vault", "lock") { $0.lockVault() })
        }
        return choices + [
            select,
            UIMenu(options: .displayInline, children: pin.map { [$0] } ?? []),
            UIMenu(options: [.displayInline, .singleSelection], children: views),
            UIMenu(
                title: String(localized: "Sort By"), options: [.displayInline, .singleSelection],
                children: sorting),
            hidden,
        ]
    }

    /// Puts a folder below its server in the list, or takes it out of there.
    private func pinAction(for folder: RemotePath) -> UIAction {
        let isPinned = app.servers.isPinned(folder, on: server.id)
        return action(isPinned ? "Unpin Folder" : "Pin Folder", isPinned ? "pin.slash" : "pin") {
            $0.setPinned(folder, !isPinned)
        }
    }

    func action(
        _ title: LocalizedStringResource, _ symbol: String, _ attributes: UIMenuElement.Attributes = [],
        _ handler: @escaping (FolderViewController) -> Void
    ) -> UIAction {
        UIAction(
            title: String(localized: title), image: UIImage(systemName: symbol), attributes: attributes
        ) { [weak self] _ in
            self.map(handler)
        }
    }

    override func collectionView(
        _ collectionView: UICollectionView, contextMenuConfigurationForItemsAt indexPaths: [IndexPath], point: CGPoint
    ) -> UIContextMenuConfiguration? {
        let items = indexPaths.compactMap { source.itemIdentifier(for: $0).flatMap { shown[$0] } }
        guard !items.isEmpty, connection != nil else { return nil }
        return UIContextMenuConfiguration(actionProvider: { [weak self] _ in self?.menu(for: items) })
    }

    private func menu(for items: [FileItem]) -> UIMenu {
        let change: UIMenuElement.Attributes = canChange(items) ? [] : .disabled
        let single = items.count == 1 ? items.first : nil
        var groups: [[UIMenuElement]] = []
        if let item = single {
            var inspect: [UIMenuElement] = [action("Get Info", "info.circle") { $0.showInfo([item]) }]
            if item.path != nil {
                inspect.append(action("Show in Enclosing Folder", "folder") { $0.showEnclosing(item) })
            }
            if item.kind == .symlink, connection?.session.supportsSymlinks() == true {
                inspect.append(action("Show Original", "arrow.turn.up.right") { $0.showOriginal(item) })
            }
            if !item.isFolder {
                inspect.append(action("Quick Look", "eye") { $0.open(item, as: .preview) })
                inspect.append(action("Edit as Text", "square.and.pencil") { $0.open(item, as: .text) })
            } else if let path = path(of: item), UIApplication.shared.supportsMultipleScenes {
                let server = server
                inspect.append(
                    UIWindowScene.ActivationAction { _ in .init(userActivity: MainViewController.activity(server, [path])) })
            }
            groups.append(inspect)
        } else {
            groups.append([action("Get Info", "info.circle") { $0.showInfo(items) }])
        }
        var modify: [UIMenuElement] = []
        if let item = single { modify.append(action("Rename…", "pencil", change) { $0.rename(item) }) }
        modify.append(action("Move…", "folder", change) { $0.move(items) })
        if canEditPermissions {
            modify.append(action("Permissions…", "lock") { $0.changePermissions(of: items) })
        }
        groups.append(modify)
        groups.append([
            action("Download", "arrow.down.circle") { $0.download(items) },
            action("Copy to Server…", "arrow.right.circle", otherServers.isEmpty ? .disabled : []) {
                $0.copyToServer(items)
            },
        ])
        var sharing: [UIMenuElement] = []
        if let item = single {
            sharing.append(action("Copy Path", "doc.on.doc") { UIPasteboard.general.string = $0.path(of: item)?.text })
            if item.kind == .file, connection?.session.supportsLinks() == true {
                sharing.append(
                    UIMenu(
                        title: String(localized: "Copy Link"), image: UIImage(systemName: "link"),
                        children: [
                            action("Valid for 1 Hour", "clock") { $0.copyLink(to: item, hours: 1) },
                            action("Valid for 1 Day", "clock") { $0.copyLink(to: item, hours: 24) },
                            action("Valid for 7 Days", "clock") { $0.copyLink(to: item, hours: 7 * 24) },
                        ]))
            }
        }
        // A link may lead to a file, which only shows once it is followed.
        if items.allSatisfy({ [.file, .symlink].contains($0.kind) }) {
            sharing.append(
                UIMenu(
                    title: String(localized: "Calculate Hash"), image: UIImage(systemName: "number"),
                    children: hashAlgorithms().map { algorithm in
                        UIAction(title: hashName(algorithm: algorithm)) { [weak self] _ in
                            self?.calculateHashes(of: items, algorithm)
                        }
                    }))
        }
        sharing.append(action("Share…", "square.and.arrow.up") { $0.share(items, from: nil) })
        if let item = single, item.isFolder, let path = path(of: item) { sharing.append(pinAction(for: path)) }
        groups.append(sharing)
        groups.append([action("Delete…", "trash", change.union(.destructive)) { $0.delete(items) }])
        return UIMenu(children: groups.map { UIMenu(options: .displayInline, children: $0) })
    }

    private func swipeActions(at index: IndexPath) -> UISwipeActionsConfiguration? {
        guard let item = source.itemIdentifier(for: index).flatMap({ shown[$0] }), canChange([item]) else { return nil }
        let delete = UIContextualAction(
            style: .destructive, title: String(localized: "Delete")
        ) { [weak self] _, _, done in
            self?.delete([item])
            // It goes once the server says so.
            done(false)
        }
        delete.image = UIImage(systemName: "trash")
        let rename = UIContextualAction(style: .normal, title: String(localized: "Rename")) { [weak self] _, _, done in
            self?.rename(item)
            done(true)
        }
        rename.image = UIImage(systemName: "pencil")
        let actions = UISwipeActionsConfiguration(actions: [delete, rename])
        actions.performsFirstActionWithFullSwipe = false
        return actions
    }

    // MARK: Commands

    override var canBecomeFirstResponder: Bool { true }

    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
        switch action {
        case #selector(newFolder), #selector(uploadFiles): canAdd
        case #selector(newSymlink): canAdd && connection?.session.supportsSymlinks() == true
        case #selector(newVault): canAdd && browser.openVault == nil
        case #selector(lockVault): browser.openVault != nil
        case #selector(moveSelection), #selector(deleteSelection): canChange(selection) && !selection.isEmpty
        case #selector(renameSelection): canChange(selection) && selection.count == 1
        case #selector(editPermissions): canEditPermissions && !selection.isEmpty
        case #selector(showInfo as () -> Void): !selection.isEmpty
        case #selector(showOriginalSelection):
            selection.count == 1 && selection[0].kind == .symlink && connection?.session.supportsSymlinks() == true
        case #selector(downloadSelection), #selector(shareSelection): !selection.isEmpty
        case #selector(copySelectionToServer): !selection.isEmpty && !otherServers.isEmpty
        case #selector(goUp): browser.canGoUp
        case #selector(selectAll): !shown.isEmpty
        default: super.canPerformAction(action, withSender: sender)
        }
    }

    override func validate(_ command: UICommand) {
        super.validate(command)
        switch command.action {
        case #selector(showAsList): command.state = Preferences.showsIcons ? .off : .on
        case #selector(showAsIcons): command.state = Preferences.showsIcons ? .on : .off
        case #selector(toggleHiddenFiles): command.state = Preferences.showsHiddenFiles ? .on : .off
        default: break
        }
    }

    func showInfo() { showInfo(selection) }
    func showOriginalSelection() { selection.first.map(showOriginal) }
    @objc func shareSelection() { share(selection, from: share) }
    @objc func downloadSelection() { download(selection) }
    @objc func copySelectionToServer() { copyToServer(selection) }
    func renameSelection() { selection.first.map(rename) }
    func editPermissions() { changePermissions(of: selection) }
    @objc func moveSelection() { move(selection) }
    @objc func deleteSelection() { delete(selection) }
    func showAsList() { Preferences.showsIcons = false }
    func showAsIcons() { Preferences.showsIcons = true }
    func toggleHiddenFiles() { Preferences.showsHiddenFiles.toggle() }
    func refreshFolder() {
        browser.refresh()
        if looking != nil { look(isNew: true) }
    }
    func lockVault() {
        guard let vault = browser.openVault else { return }
        browser.connection?.lockVault(vault)
        go(to: vault)
    }
    func goUp() { if browser.canGoUp, let folder { go(to: folder.parent()) } }

    func push(_ folder: RemotePath, select: Data? = nil) {
        let next = FolderViewController(app: app, server: server, folder: folder, select: select)
        if let connection, connection.ordinary != nil { next.inheritedSudo = connection }
        navigationController?.pushViewController(next, animated: true)
    }

    /// Leaves the search for the folder that something was found in.
    private func showEnclosing(_ item: FileItem) {
        if let path = item.path { reveal(path.parent(), select: path.name()) }
    }

    func reveal(_ folder: RemotePath, select: Data?) {
        if folder == self.folder {
            let wasSearching = isSearching
            endSearch()
            if !wasSearching, let select,
                let id = source.snapshot().itemIdentifiers.first(where: { $0.name == select }),
                let index = source.indexPath(for: id)
            {
                collectionView.scrollToItem(at: index, at: .centeredVertically, animated: true)
            } else {
                browser.refresh(select: select)
            }
        } else {
            push(folder, select: select)
        }
    }
}

extension FolderViewController: UISearchResultsUpdating {
    func updateSearchResults(for controller: UISearchController) {
        // Also called when the search bar only got or lost the keyboard.
        let text = (controller.searchBar.text ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard text != sought else { return }
        sought = text
        look(isNew: false)
        updateButtons()
    }
}
