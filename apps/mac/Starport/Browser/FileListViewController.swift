import AppKit
import StarportCore
import UniformTypeIdentifiers

/// The files in a folder, with folders inside it opening in place as in Finder.
final class FileListViewController: NSViewController {
    private enum Column: String, CaseIterable {
        case name, location, modified, size, kind, permissions

        var title: String {
            switch self {
            case .name: String(localized: "Name")
            case .location: String(localized: "Location")
            case .modified: String(localized: "Date Modified")
            case .size: String(localized: "Size")
            case .kind: String(localized: "Kind")
            case .permissions: String(localized: "Permissions")
            }
        }

        var width: CGFloat {
            switch self {
            case .name: 240
            case .location: 180
            case .modified: 150
            case .size: 80
            case .kind: 130
            case .permissions: 90
            }
        }
    }

    let outline = FileOutlineView()
    private let transfers: TransferCenter
    private let edits: EditCenter
    private(set) var root: FileNode?
    private(set) var connection: Connection?
    private var order = FileOrder()
    private var loads: [ObjectIdentifier: Task<Void, Never>] = [:]
    private var isReloading = false
    private let observers = Observers()
    /// What is being dragged from here, for our own windows to accept.
    private(set) var dragged: [FileNode] = []
    private var promises = PromiseBatch()
    /// What is inside of them comes along when they are dragged. Unknown until needed.
    private var selectedFolders: Set<RemotePath>?

    var onOpenFolder: (RemotePath) -> Void = { _ in }
    var onReveal: (_ folder: RemotePath, _ select: Data?) -> Void = { _, _ in }
    var onPreview: () -> Void = {}
    /// See `SudoHost`, which asks for this.
    var onEnterSudo: (_ ordinary: Connection, _ task: String?) async throws -> Connection = { _, _ in
        throw CancellationError()
    }
    /// The number of rows or the selection changed.
    var onChange: () -> Void = {}

    /// What to look for in this folder and all below. Shows what is in the folder if it is empty.
    var searchText = "" {
        didSet { if searchText != oldValue { look(isNew: false) } }
    }
    private var search: Search?
    private var following: Task<Void, Never>?
    /// What was found so far, where the contents of the folder are otherwise.
    private var results: FileNode?
    private(set) var searchState: SearchState?
    /// Folders that were open before, to be opened again afterwards.
    private var openBefore: [FileNode] = []
    /// The user went elsewhere, or wants to see the folder.
    var onSearchEnded: () -> Void = {}

    init(transfers: TransferCenter, edits: EditCenter) {
        self.transfers = transfers
        self.edits = edits
        super.init(nibName: nil, bundle: nil)
        order.foldersOnTop = Preferences.foldersOnTop
        observers.observe(Preferences.didChange) { [weak self] _ in
            guard let self else { return }
            if order.foldersOnTop != Preferences.foldersOnTop {
                order.foldersOnTop = Preferences.foldersOnTop
                rearrange()
            } else {
                applyFilter()
                if isSearching { look(isNew: false) }
            }
        }
        observers.observe(Connection.didChangeFolder) { [weak self] notification in
            guard let self, notification.object as? Connection === connection,
                let folder = notification.userInfo?[Connection.folderKey] as? RemotePath
            else { return }
            // The browser takes care of the folder it shows, and a search of what it has found.
            for top in [root, results].compactMap(\.self) {
                for node in top.loadedFolders where node !== top && node.path == folder { load(node, fresh: true) }
            }
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    // MARK: View

    override func loadView() {
        for column in Column.allCases {
            let tableColumn = NSTableColumn(identifier: .init(column.rawValue))
            tableColumn.title = column.title
            tableColumn.width = column.width
            tableColumn.minWidth = column == .name ? 120 : 50
            if column != .location {
                tableColumn.sortDescriptorPrototype = NSSortDescriptor(
                    key: column.rawValue, ascending: [.name, .kind, .permissions].contains(column))
            }
            if column == .size { tableColumn.headerCell.alignment = .right }
            tableColumn.isHidden = column == .permissions
            outline.addTableColumn(tableColumn)
            if column == .name { outline.outlineTableColumn = tableColumn }
        }
        outline.sortDescriptors = [NSSortDescriptor(key: Column.name.rawValue, ascending: true)]
        outline.style = .inset
        outline.rowHeight = 22
        outline.usesAlternatingRowBackgroundColors = true
        outline.allowsMultipleSelection = true
        outline.allowsColumnReordering = true
        outline.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        outline.autoresizesOutlineColumn = false
        outline.dataSource = self
        outline.delegate = self
        outline.target = self
        outline.doubleAction = #selector(doubleClicked)
        outline.onReturn = { [weak self] in self?.renameSelected() }
        outline.onSpace = { [weak self] in self?.onPreview() }
        outline.setAccessibilityLabel(String(localized: "Files"))
        outline.registerForDraggedTypes([.fileURL] + NSFilePromiseReceiver.readableDraggedTypes.map {
            NSPasteboard.PasteboardType($0)
        })
        outline.setDraggingSourceOperationMask(.copy, forLocal: false)
        // With ⌘ held down, all that is left of this is `generic`.
        outline.setDraggingSourceOperationMask([.copy, .move, .generic], forLocal: true)
        if Preferences.savesLayout {
            outline.autosaveName = "Files"
            outline.autosaveTableColumns = true
        }
        // Whatever was saved, it is of use only while searching.
        showLocations(results != nil)
        outline.menu = MainMenu.fileContextMenu()
        outline.menu?.delegate = self
        outline.headerView?.menu = columnMenu()

        let scroll = NSScrollView()
        scroll.documentView = outline
        scroll.hasVerticalScroller = true
        scroll.hasHorizontalScroller = true
        view = scroll
    }

    private func columnMenu() -> NSMenu {
        let menu = NSMenu()
        for column in Column.allCases where column != .name && column != .location {
            let item = menu.addItem(withTitle: column.title, action: #selector(toggleColumn), keyEquivalent: "")
            item.target = self
            item.representedObject = column.rawValue
        }
        menu.delegate = self
        return menu
    }

    @objc private func toggleColumn(_ sender: NSMenuItem) {
        guard let id = sender.representedObject as? String,
            let column = outline.tableColumn(withIdentifier: .init(id))
        else { return }
        column.isHidden.toggle()
    }

    // MARK: Contents

    func clear() {
        endSearch()
        loads.values.forEach { $0.cancel() }
        loads = [:]
        root = nil
        connection = nil
        outline.reloadData()
        onChange()
    }

    /// Everything stays as it is, but from now on this is about the same files as root sees them.
    func elevate(to connection: Connection) {
        guard let ordinary = connection.ordinary, ordinary === self.connection else { return }
        self.connection = connection
        // Only what was refused before is left to look into.
        search?.goOn(session: connection.session)
    }

    /// Shows a folder, or updates it if it is already shown.
    func show(_ items: [FileItem], in folder: RemotePath, of connection: Connection, select: Data?) async {
        let sorted = await order.sort(items)
        if root?.path == folder, self.connection === connection { await waitForInteraction() }
        guard !Task.isCancelled else { return }
        let isElsewhere = root?.path != folder
        if isElsewhere || self.connection !== connection {
            if isElsewhere { endSearch() }
            loads.values.forEach { $0.cancel() }
            loads = [:]
            self.connection = connection
            root = FileNode(root: folder)
            openBefore = []
            if isSearching {
                // Something else may be in reach now.
                look(isNew: true)
            } else {
                outline.reloadData()
                outline.scrollRowToVisible(0)
            }
        }
        guard let root else { return }
        update(root, with: sorted)
        if results == nil, let select, let node = root.visible.first(where: { $0.item.rawName == select }) {
            self.select([node])
        }
        // What is open further down may have changed as well.
        let top = results ?? root
        for node in top.loadedFolders where node !== top && outline.isItemExpanded(node) {
            load(node, fresh: true)
        }
    }

    private func update(_ node: FileNode, with sorted: [FileItem]) {
        // An unchanged listing needs neither a new node index nor an outline reload.
        if node.children?.elementsEqual(sorted, by: { $0.item == $1 }) == true { return onChange() }
        node.update(sorted)
        node.filter(isIncluded)
        reload(node)
    }

    private var isIncluded: (FileItem) -> Bool {
        let showHidden = Preferences.showsHiddenFiles
        return { showHidden || !$0.isHidden }
    }

    private func applyFilter() {
        for top in [root, results].compactMap(\.self) {
            top.filter(isIncluded)
            reload(top)
        }
    }

    /// The outline keeps rows selected, not items, so that is done here.
    private func reload(_ node: FileNode) {
        // While searching, the folder is there only in the background, and the other way around.
        let outermost = node.outermost
        guard results == nil ? outermost === root : outermost === results || outermost.item.path != nil else {
            return onChange()
        }
        // A name may just be edited. Taking its row away from under it ends that, too, but AppKit then trips
        // over the row that is missing, and takes everything else that is going on down with it.
        if isEditingName { view.window?.makeFirstResponder(outline) }
        let selected = selection
        selectedFolders = nil
        isReloading = true
        outline.reloadItem(node === root || node === results ? nil : node, reloadChildren: true)
        isReloading = false
        select(selected, scroll: false)
        onChange()
    }

    // Background updates must not commit a partial name or move a different file under a context menu.
    private var isChoosingCommand = false

    private func waitForInteraction() async {
        while (hasTypedName || isChoosingCommand), !Task.isCancelled {
            try? await Task.sleep(for: .milliseconds(100))
        }
    }

    private var isEditingName: Bool {
        guard let editor = view.window?.firstResponder as? NSTextView else { return false }
        return editor.isFieldEditor && editor.isDescendant(of: outline)
    }

    /// Whether there is anything to lose. Otherwise, whoever refreshes gets to see what is new.
    private var hasTypedName: Bool {
        guard isEditingName, let editor = view.window?.firstResponder as? NSTextView else { return false }
        return (outline.item(atRow: outline.row(for: editor)) as? FileNode)?.item.name != editor.string
    }

    private func rearrange() {
        guard let root else { return }
        let order = order
        let found = results.map { results in results.loadedFolders.filter { $0 !== results } } ?? []
        Task {
            if let search, let searchState { await show(searchState, of: search) }
            for node in root.loadedFolders + found {
                guard await node.rearrange(order, ifCurrent: { order == self.order && root === self.root }) else {
                    continue
                }
                node.filter(isIncluded)
                reload(node)
            }
        }
    }

    private func load(_ node: FileNode, fresh: Bool = false) {
        guard let connection else { return }
        let id = ObjectIdentifier(node)
        loads[id]?.cancel()
        let path = node.path
        loads[id] = Task {
            do {
                let items = try await connection.contents(of: path, fresh: fresh)
                let sorted = await order.sort(items)
                await waitForInteraction()
                guard !Task.isCancelled else { return }
                loads[id] = nil
                update(node, with: sorted)
            } catch {
                guard !Task.isCancelled else { return }
                loads[id] = nil
                outline.collapseItem(node)
                if !error.isCancellation {
                    present(error, String(localized: "Couldn't open “\(node.item.name)”"))
                }
            }
            onChange()
        }
        onChange()
    }

    var isLoading: Bool { !loads.isEmpty }

    // MARK: Searching

    var isSearching: Bool { search != nil }

    /// What was found takes the place of the folder.
    var showsResults: Bool { results != nil }

    /// Goes back to showing the folder.
    func endSearch() {
        guard !searchText.isEmpty else { return }
        searchText = ""
        onSearchEnded()
    }

    /// Starts over.
    func searchAgain() {
        if isSearching { look(isNew: true) }
    }

    /// Unless it `isNew`, this makes use of what was found before.
    private func look(isNew: Bool) {
        following?.cancel()
        let previous = search
        search = nil
        defer { previous?.end() }
        let text = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, let root, let connection else {
            hideResults()
            return
        }
        let next = connection.session.search(
            folder: root.path, text: text, showsHidden: Preferences.showsHiddenFiles, previous: isNew ? nil : previous)
        search = next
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
        guard self.search === search else { return }
        // Results may come in all the time, which is no reason to end what the user is doing.
        while isEditingName, !Task.isCancelled { try? await Task.sleep(for: .milliseconds(100)) }
        await waitForInteraction()
        guard self.search === search, !Task.isCancelled else { return }
        searchState = state
        let order = order
        let sorted = await order.sort(state.hits.map { FileItem($0) })
        await waitForInteraction()
        // Something newer or in another order may have been faster.
        guard self.search === search, order == self.order, searchState?.revision == state.revision, let root else {
            return
        }
        if let results {
            update(results, with: sorted)
        } else {
            openBefore = root.loadedFolders.filter { $0 !== root && outline.isItemExpanded($0) }
            let results = FileNode(root: root.path)
            self.results = results
            showLocations(true)
            update(results, with: sorted)
            outline.scrollRowToVisible(0)
        }
        if let renamed, let node = results?.visible.first(where: { $0.path == renamed }) {
            self.renamed = nil
            select([node])
        }
    }

    private func hideResults() {
        searchState = nil
        renamed = nil
        guard results != nil else { return onChange() }
        results = nil
        showLocations(false)
        guard let root else { return }
        reload(root)
        for folder in openBefore { outline.expandItem(folder) }
        openBefore = []
    }

    private func showLocations(_ shows: Bool) {
        outline.tableColumn(withIdentifier: .init(Column.location.rawValue))?.isHidden = !shows
    }

    var canShowEnclosing: Bool { showsResults && targets.count == 1 }

    /// Leaves the search for the folder that something was found in.
    func showEnclosing() {
        guard canShowEnclosing, let path = targets.first?.path else { return }
        onReveal(path.parent(), path.name())
    }

    // MARK: Selection

    var count: Int { (results ?? root)?.visible.count ?? 0 }

    var selection: [FileNode] {
        outline.selectedRowIndexes.compactMap { outline.item(atRow: $0) as? FileNode }
    }

    /// What a menu command applies to: the row that was right-clicked if it is not selected.
    var targets: [FileNode] {
        let clicked = outline.clickedRow
        if clicked >= 0, !outline.selectedRowIndexes.contains(clicked) {
            return (outline.item(atRow: clicked) as? FileNode).map { [$0] } ?? []
        }
        return selection
    }

    /// Like `targets`, but without what is inside of another target.
    var separateTargets: [FileNode] { Self.separate(targets) }

    /// Leaves out what is inside of another one, as it goes wherever that goes.
    private static func separate(_ nodes: [FileNode]) -> [FileNode] {
        let folders = paths(ofFoldersIn: nodes)
        // A search may have found something that also shows in a folder that is open.
        var seen: Set<RemotePath> = []
        return nodes.filter { node in
            let path = node.path
            return !isInside(folders, path) && seen.insert(path).inserted
        }
    }

    private static func paths(ofFoldersIn nodes: [FileNode]) -> Set<RemotePath> {
        Set(nodes.filter(\.item.isFolder).map(\.path))
    }

    /// By path, as a search shows things without the folders they are in.
    private static func isInside(_ folders: Set<RemotePath>, _ path: RemotePath) -> Bool {
        !folders.isEmpty && path.ancestry.contains { $0 != path && folders.contains($0) }
    }

    func selectTargets() { select(targets, scroll: false) }

    /// Nothing if it is scrolled out of view.
    func iconFrameOnScreen(of path: RemotePath) -> NSRect? {
        let rows = outline.rows(in: outline.visibleRect)
        let row = (rows.lowerBound..<rows.upperBound).first { (outline.item(atRow: $0) as? FileNode)?.path == path }
        let column = outline.column(withIdentifier: .init(Column.name.rawValue))
        guard let row, let window = outline.window,
            let cell = outline.view(atColumn: column, row: row, makeIfNecessary: false) as? NameCell,
            let icon = cell.imageView
        else { return nil }
        return window.convertToScreen(icon.convert(icon.bounds, to: nil))
    }

    private func select(_ nodes: [FileNode], scroll: Bool = true) {
        let rows = IndexSet(nodes.map { outline.row(forItem: $0) }.filter { $0 >= 0 })
        outline.selectRowIndexes(rows, byExtendingSelection: false)
        if scroll, let first = rows.first { outline.scrollRowToVisible(first) }
    }

    // MARK: Opening

    @objc private func doubleClicked() {
        guard outline.clickedRow >= 0 else { return }
        openTargets(downloads: Preferences.settings.doubleClick == .download)
    }

    /// The names of those that can be opened in an app.
    var filesToOpen: [String] {
        targets.filter { $0.item.kind == .file || $0.item.kind == .symlink }.map(\.item.name)
    }

    var canShowOriginal: Bool {
        targets.count == 1 && targets[0].item.kind == .symlink && connection?.session.supportsSymlinks() == true
    }

    /// Resolves the targeted symbolic link and reveals its original item.
    func showOriginal() {
        guard canShowOriginal, let node = targets.first, let connection else { return }
        let path = node.path
        let name = node.item.name
        let start = root?.path
        perform(String(localized: "Couldn't show the original of “\(name)”")) { [weak self] in
            guard let self else { return }
            var target = path
            try await change(on: connection, String(localized: "Following “\(name)”")) {
                target = try await $0.session.resolve(path)
            }
            guard isShowing(connection), root?.path == start else { return }
            let folder = target.parent()
            let select = target.name()
            if folder == root?.path { endSearch() }
            if folder == root?.path, let select,
                let existing = root?.visible.first(where: { $0.item.rawName == select })
            {
                self.select([existing])
            } else {
                onReveal(folder, select)
            }
        }
    }

    /// Whether there is a single file that others could get a link to.
    var canCopyLink: Bool {
        targets.count == 1 && targets[0].item.kind == .file && connection?.session.supportsLinks() == true
    }

    func copyLink(hours: Int) {
        guard canCopyLink, let node = targets.first, let connection else { return }
        let path = node.path
        perform(String(localized: "Couldn't create a link to “\(node.item.name)”")) {
            let link = try await connection.session.link(to: path, hours: hours)
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(link, forType: .string)
        }
    }

    /// A link may lead to a file, which only shows once it is followed.
    var canCalculateHashes: Bool {
        connection != nil && !targets.isEmpty && targets.allSatisfy { [.file, .symlink].contains($0.item.kind) }
    }

    func calculateHashes(_ algorithm: HashAlgorithm) {
        let targets = targets
        guard canCalculateHashes, let connection, let window = view.window else { return }
        let what = Words.nameOrCount(targets.map(\.item.name))
        let hashing = connection.session.hashing(paths: targets.map(\.path), algorithm: algorithm)
        let title = String(localized: "\(hashName(algorithm: algorithm)) of \(what)")
        HashAlert(title: title, hashing: hashing, isSingle: targets.count == 1).begin(in: window) { [weak self] error in
            self?.present(error, String(localized: "Couldn't calculate the hash of \(what)"))
        }
    }

    /// Goes to a folder. Files are opened in an app, by default the one that suits them.
    func openTargets(with app: URL? = nil, downloads: Bool = false) {
        let targets = targets
        if targets.count == 1, targets[0].item.isFolder {
            onOpenFolder(targets[0].path)
            return
        }
        let files = targets.filter { !$0.item.isFolder }
        guard files.count > 20, !downloads, let window = view.window else {
            open(files, with: app, downloads: downloads)
            return
        }
        let alert = NSAlert()
        alert.messageText = String(localized: "Open \(files.count) files at once?")
        alert.addButton(withTitle: String(localized: "Open"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [weak self] response in
            if response == .alertFirstButtonReturn { self?.open(files, with: app) }
        }
    }

    private func open(_ files: [FileNode], with app: URL?, downloads prefersDownloads: Bool = false) {
        guard let connection else { return }
        var downloads: [FileNode] = []
        for node in files {
            let path = node.path
            let name = node.item.name
            let isLink = node.item.kind == .symlink
            // An app that was picked by hand is what the user wants, whatever the file is.
            let opens = !prefersDownloads && node.item.kind != .other && (app != nil || Editors.opens(name))
            if !opens && !isLink {
                downloads.append(node)
                continue
            }
            perform(String(localized: "Couldn't open “\(name)”")) { [weak self, edits] in
                if isLink, try await connection.session.isFolder(path) {
                    if files.count == 1 { self?.onOpenFolder(path) }
                } else if opens {
                    guard let self else { return }
                    try await change(on: connection, String(localized: "Opening “\(name)”")) {
                        try await edits.open(path, named: name, on: $0, with: app)
                    }
                } else {
                    guard let self, self.connection === connection, node.path == path else { return }
                    self.download([node], to: nil)
                }
            }
        }
        download(downloads, to: nil)
    }

    // MARK: Changing things

    private var running: Set<UUID> = []
    var isWorking: Bool { !running.isEmpty || searchState?.isRunning == true }
    private var work: [UUID: Task<Void, Never>] = [:]

    /// Runs something short on the server, and says so if it fails.
    private func perform(_ failure: String, _ action: @escaping () async throws -> Void) {
        let id = UUID()
        running.insert(id)
        work[id] = Task {
            do {
                try await action()
            } catch where !error.isCancellation {
                present(error, failure)
            } catch {}
            running.remove(id)
            work[id] = nil
            onChange()
        }
        onChange()
    }

    /// Gives up on whatever is being waited for.
    func stop() {
        work.values.forEach { $0.cancel() }
        for task in loads.values { task.cancel() }
        loads = [:]
        search?.stop()
        onChange()
    }

    private func present(_ error: any Error, _ message: String) {
        let alert = NSAlert()
        alert.messageText = message
        alert.informativeText = error.localizedDescription
        if let window = view.window { alert.beginSheetModal(for: window) }
    }

    /// Whether things can be put into, renamed in or deleted from a folder.
    private func canChange(_ folder: RemotePath) -> Bool {
        connection?.isTopList(folder) == false
    }

    /// To the folder that is shown. It is not while searching, so nobody could tell where things go.
    var canAdd: Bool { !isSearching && root.map { canChange($0.path) } == true }

    var canChangeTargets: Bool { targets.allSatisfy { canChange($0.path.parent()) } }

    func newFolder() {
        guard canAdd, let root, let connection else { return }
        let names = Set((root.children ?? []).map { $0.item.name.lowercased() })
        let plain = String(localized: "untitled folder")
        let name = ([plain] + (2...999).map { String(localized: "untitled folder \($0)") })
            .first { !names.contains($0.lowercased()) } ?? plain
        let raw = Data(name.utf8)
        perform(String(localized: "Couldn't create folder")) { [weak self] in
            guard let self else { return }
            let path = root.path.child(name: raw)
            try await change(
                on: connection, String(localized: "Creating “\(path.text)”")
            ) { try await $0.session.makeFolder(path) }
            let connection = current(connection)
            connection.changed(root.path)
            let items = try await connection.contents(of: root.path, fresh: true)
            guard self.root === root else { return }
            await show(items, in: root.path, of: connection, select: raw)
            renameSelected()
        }
    }

    func newSymlink() {
        guard canAdd, let root, let connection, connection.session.supportsSymlinks(), let window = view.window else {
            return
        }
        let alert = NSAlert()
        alert.messageText = String(localized: "New Symbolic Link")
        alert.informativeText = String(localized: "Relative paths start in this folder.")
        let name = NSTextField()
        let target = NSTextField()
        name.placeholderString = String(localized: "Name")
        target.placeholderString = String(localized: "Target path")
        let fields = NSStackView(views: [name, target])
        fields.orientation = .vertical
        fields.alignment = .leading
        for field in [name, target] {
            field.widthAnchor.constraint(equalToConstant: 320).isActive = true
        }
        fields.frame.size = fields.fittingSize
        alert.accessoryView = fields
        alert.window.initialFirstResponder = name
        alert.addButton(withTitle: String(localized: "Create"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [weak self] response in
            guard let self, response == .alertFirstButtonReturn else { return }
            let text = name.stringValue
            let path = target.stringValue
            let failure = String(localized: "Couldn't create the symbolic link")
            guard !text.isEmpty, text != ".", text != "..", !text.contains("/"), !path.isEmpty else {
                let message = String(localized: "Enter a name without “/” and a target path.")
                present(StarportError.Failed(kind: .invalidInput, message: message), failure)
                return
            }
            let raw = Data(text.precomposedStringWithCanonicalMapping.utf8)
            perform(failure) { [weak self] in
                guard let self else { return }
                let link = root.path.child(name: raw)
                try await change(on: connection, String(localized: "Creating “\(link.text)”")) {
                    try await $0.session.symlink(link, target: path)
                }
                let connection = current(connection)
                connection.changed(root.path)
                let items = try await connection.contents(of: root.path, fresh: true)
                guard self.root === root else { return }
                await show(items, in: root.path, of: connection, select: raw)
            }
        }
    }

    func newVault() {
        guard canAdd, let root, let connection, let window = view.window else { return }
        let alert = NSAlert()
        alert.messageText = String(localized: "New Vault")
        alert.informativeText = String(localized: """
            Everything in it is encrypted on this device, including names. Cryptomator can open it as well. \
            Without the password, nobody can recover the files.
            """)
        let name = NSTextField()
        let password = NSSecureTextField()
        let again = NSSecureTextField()
        name.placeholderString = String(localized: "Name")
        password.placeholderString = String(localized: "Password")
        again.placeholderString = String(localized: "Repeat password")
        let remember = NSButton(
            checkboxWithTitle: String(localized: "Remember in Keychain"), target: nil, action: nil)
        let fields = NSStackView(views: [name, password, again, remember])
        fields.orientation = .vertical
        fields.alignment = .leading
        for field in [name, password, again] {
            field.widthAnchor.constraint(equalToConstant: 320).isActive = true
        }
        fields.frame.size = fields.fittingSize
        alert.accessoryView = fields
        alert.window.initialFirstResponder = name
        alert.addButton(withTitle: String(localized: "Create"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [weak self] response in
            guard let self, response == .alertFirstButtonReturn else { return }
            let (text, secret, isRemembered) = (name.stringValue, password.stringValue, remember.state == .on)
            let failure = String(localized: "Couldn't create the vault")
            guard !text.isEmpty, text != ".", text != "..", !text.contains("/") else {
                let message = String(localized: "A name cannot be empty or contain “/”.")
                present(StarportError.Failed(kind: .invalidInput, message: message), failure)
                return
            }
            guard secret == again.stringValue else {
                let message = String(localized: "The passwords are not the same.")
                present(StarportError.Failed(kind: .invalidInput, message: message), failure)
                return
            }
            let raw = Data(text.precomposedStringWithCanonicalMapping.utf8)
            perform(failure) { [weak self] in
                guard let self else { return }
                let vault = root.path.child(name: raw)
                try await change(on: connection, String(localized: "Creating “\(vault.text)”")) {
                    try await $0.session.createVault(vault, password: secret, remember: isRemembered)
                }
                let connection = current(connection)
                connection.changed(root.path)
                let items = try await connection.contents(of: root.path, fresh: true)
                guard self.root === root else { return }
                await show(items, in: root.path, of: connection, select: raw)
            }
        }
    }

    func renameSelected() {
        guard targets.count == 1, canChangeTargets, let node = targets.first else { return }
        let row = outline.row(forItem: node)
        let column = outline.column(withIdentifier: .init(Column.name.rawValue))
        outline.scrollRowToVisible(row)
        guard let cell = outline.view(atColumn: column, row: row, makeIfNecessary: true) as? NameCell else { return }
        cell.beginEditing(selecting: node.item)
    }

    /// By the user among what was found, to be selected again.
    private var renamed: RemotePath?

    fileprivate func rename(_ node: FileNode, to name: String) {
        guard let connection, name != node.item.name else { return }
        let failure = String(localized: "Couldn't rename “\(node.item.name)”")
        guard !name.isEmpty, name != ".", name != "..", !name.contains("/") else {
            present(
                StarportError.Failed(
                    kind: .invalidInput, message: String(localized: "A name cannot be empty or contain “/”.")), failure)
            return
        }
        let (old, kind) = (node.path, node.item.kind)
        let folder = old.parent()
        // Not there for what a search has found, which then finds out by itself.
        let parent = node.parent
        let raw = Data(name.precomposedStringWithCanonicalMapping.utf8)
        perform(failure) { [weak self] in
            let new = folder.child(name: raw)
            guard let self else { return }
            try await change(on: connection, String(localized: "Renaming “\(old.text)” to “\(name)”")) {
                try await $0.session.rename(old, kind, to: new)
            }
            let connection = current(connection)
            connection.moved(old, to: new, isFolder: kind == .directory)
            if parent == nil { renamed = new }
            let items = try await connection.contents(of: folder, fresh: true)
            if let parent {
                let sorted = await order.sort(items)
                update(parent, with: sorted)
                if let renamed = parent.visible.first(where: { $0.item.rawName == raw }) { select([renamed]) }
            }
            connection.changed(folder)
        }
    }

    /// Not every server has them.
    var canEditPermissions: Bool { connection?.server.kind.hasPermissions == true }

    /// Shows what there is to know about the targets, where permissions can be changed as well.
    func showInfo() {
        let targets = targets
        guard let connection, let window = view.window, !targets.isEmpty else { return }
        let what = Words.nameOrCount(targets.map(\.item.name))
        let files = targets.map { (path: $0.path, item: $0.item) }
        let paths = files.map(\.path)
        let hasPermissions = canEditPermissions
        perform(String(localized: "Couldn't show the info of \(what)")) { [weak self] in
            var modes: ModeEdit?
            var problem: String?
            if hasPermissions {
                do {
                    modes = try await connection.session.modes(of: paths)
                } catch let error as StarportError where !error.isTransient && !error.isCancellation {
                    // Such as of a link that leads nowhere. There is more to see than that.
                    problem = error.message
                }
            }
            guard let self else { return }
            let measure = connection.session.measure(files)
            let totals = measure.state()
            let info = InfoAlert(files, edit: modes, problem: problem, totals: totals)
            let following = Task {
                // From what is shown, as it may be done by the time this starts.
                var state = totals
                while state.isRunning, let newer = try? await measure.changed(after: state) {
                    state = newer
                    info.show(state)
                }
            }
            info.alert.beginSheetModal(for: window) { response in
                following.cancel()
                measure.end()
                guard response == .alertFirstButtonReturn, let edit = info.edit else { return }
                self.setPermissions(of: paths, to: edit, on: connection, what)
            }
        }
    }

    private func setPermissions(of paths: [RemotePath], to edit: ModeEdit, on connection: Connection, _ what: String) {
        perform(String(localized: "Couldn't change the permissions of \(what)")) {
            // Some may have changed even if others couldn't.
            defer { Set(paths.map { $0.parent() }).forEach(self.current(connection).changed) }
            try await self.change(on: connection, String(localized: "Changing the permissions of \(what)")) {
                try await $0.session.setModes(of: paths, to: edit)
            }
        }
    }

    func deleteTargets() {
        let targets = separateTargets
        guard let connection, let window = view.window, !targets.isEmpty, canChangeTargets else { return }
        let alert = NSAlert()
        let what = Words.nameOrCount(targets.map(\.item.name))
        alert.messageText = String(localized: "Delete \(what) from “\(connection.server.title)”?")
        alert.informativeText = targets.contains { $0.item.isFolder }
            ? String(localized: "Folder contents will also be deleted. This cannot be undone.")
            : String(localized: "This cannot be undone.")
        alert.addButton(withTitle: String(localized: "Delete")).hasDestructiveAction = true
        alert.addButton(withTitle: String(localized: "Cancel"))
        let files = targets.map { ($0.path, $0.item) }
        alert.beginSheetModal(for: window) { [transfers] response in
            guard response == .alertFirstButtonReturn else { return }
            files.forEach { connection.gone($0.0) }
            transfers.delete(files, on: connection)
        }
    }

    /// Moves things that are being dragged.
    private func move(_ nodes: [FileNode], to folder: RemotePath, of connection: Connection) {
        let files = nodes.map { (path: $0.path, item: $0.item) }
        perform(String(localized: "Some files couldn't be moved")) { [weak self] in
            try await self?.moveWithinServer(files, to: folder, of: connection)
        }
    }

    // MARK: Transfers

    /// Without a folder, to where the user wants downloads to be.
    func downloadTargets(to folder: URL?) {
        download(separateTargets, to: folder)
    }

    private func download(_ nodes: [FileNode], to folder: URL?) {
        guard let connection, !nodes.isEmpty else { return }
        // Nobody wants to be asked about what is in Downloads already.
        let keepsBoth = folder == nil && Preferences.settings.conflicts == .ask
        transfers.download(
            nodes.map { ($0.path, $0.item) }, from: connection, to: folder ?? Self.downloads,
            existing: keepsBoth ? .keepBoth : .fail)
    }

    /// The folder that the user has chosen, unless it is gone.
    static var downloads: URL {
        let chosen = Preferences.settings.downloadFolder.map { URL(filePath: $0, directoryHint: .isDirectory) }
        let isThere = (try? chosen?.checkResourceIsReachable()) ?? false
        return isThere ? chosen ?? .downloadsDirectory : .downloadsDirectory
    }

    @discardableResult
    func upload(_ files: [URL], to folder: RemotePath? = nil, baggage: [Staging] = []) -> Transfer? {
        guard let connection, let folder = folder ?? root?.path, !files.isEmpty else { return nil }
        return transfers.upload(files, to: folder, on: connection, baggage: baggage)
    }
}

extension FileListViewController: SudoHost {
    var shownConnection: Connection? { connection }

    func enterSudo(on connection: Connection, for task: String?) async throws -> Connection {
        try await onEnterSudo(connection, task)
    }
}

// MARK: - Rows

extension FileListViewController: NSOutlineViewDataSource, NSOutlineViewDelegate, NSMenuDelegate {
    private func node(_ item: Any?) -> FileNode? { item as? FileNode ?? results ?? root }

    func outlineView(_ outlineView: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
        node(item)?.visible.count ?? 0
    }

    func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        node(item)!.visible[index]
    }

    func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool {
        node(item)?.item.isFolder ?? false
    }

    func outlineViewItemWillExpand(_ notification: Notification) {
        // Folders that are open are also announced when their rows are reloaded. Loading them again
        // for that would never end.
        guard !isReloading, let node = notification.userInfo?["NSObject"] as? FileNode else { return }
        load(node)
    }

    func outlineViewSelectionDidChange(_ notification: Notification) {
        selectedFolders = nil
        onChange()
    }

    func outlineView(_ outlineView: NSOutlineView, sortDescriptorsDidChange old: [NSSortDescriptor]) {
        guard let descriptor = outlineView.sortDescriptors.first,
            let key = descriptor.key.flatMap(FileOrder.Key.init)
        else { return }
        order.key = key
        order.ascending = descriptor.ascending
        rearrange()
    }

    func outlineView(_ outlineView: NSOutlineView, typeSelectStringFor column: NSTableColumn?, item: Any) -> String? {
        column?.identifier.rawValue == Column.name.rawValue ? node(item)?.item.name : nil
    }

    func outlineView(_ outlineView: NSOutlineView, viewFor column: NSTableColumn?, item: Any) -> NSView? {
        guard let id = column?.identifier, let column = Column(rawValue: id.rawValue),
            let node = item as? FileNode
        else { return nil }
        let file = node.item
        if column == .name {
            let cell = outlineView.makeView(withIdentifier: id, owner: nil) as? NameCell ?? NameCell(id)
            cell.show(file)
            cell.onRename = { [weak self, weak node] name in
                if let node { self?.rename(node, to: name) }
            }
            return cell
        }
        let cell = outlineView.makeView(withIdentifier: id, owner: nil) as? TextCell ?? TextCell(id)
        cell.textField?.alignment = column == .size ? .right : .left
        cell.textField?.stringValue = switch column {
        case .name: file.name
        case .location: file.location ?? ""
        case .modified: file.modifiedText ?? "–"
        case .size: file.sizeText ?? "–"
        case .kind: FileKinds.description(of: file)
        case .permissions: file.permissions ?? "–"
        }
        cell.toolTip = column == .location ? file.location : nil
        return cell
    }

    func menuWillOpen(_ menu: NSMenu) {
        if menu === outline.menu { isChoosingCommand = true }
    }

    func menuDidClose(_ menu: NSMenu) {
        if menu === outline.menu { isChoosingCommand = false }
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        guard menu !== outline.menu else { return }
        for item in menu.items {
            guard let id = item.representedObject as? String else { continue }
            item.state = outline.tableColumn(withIdentifier: .init(id))?.isHidden == false ? .on : .off
        }
    }
}

// MARK: - Drag and drop

/// Files dragged out together, which then show as one transfer.
private final class PromiseBatch {
    var transfer: Transfer?
}

/// What another app gets once it is dropped there.
private struct PromisedFile {
    let path: RemotePath
    let item: FileItem
    let connection: Connection
    let batch: PromiseBatch
}

extension FileListViewController: NSFilePromiseProviderDelegate {
    func outlineView(_ outlineView: NSOutlineView, pasteboardWriterForItem item: Any) -> (any NSPasteboardWriting)? {
        guard let node = item as? FileNode, let connection else { return nil }
        // It goes along with a folder around it. What is not selected is dragged alone.
        let isSelected = { (node: FileNode) in
            let row = outlineView.row(forItem: node)
            return row >= 0 && outlineView.isRowSelected(row)
        }
        // Looked up only once for each drag, as there may be thousands of files.
        let folders = selectedFolders ?? Self.paths(ofFoldersIn: selection)
        selectedFolders = folders
        if !folders.isEmpty, isSelected(node), Self.isInside(folders, node.path) { return nil }
        let type: UTType = node.item.isFolder
            ? .folder : UTType(filenameExtension: node.item.fileExtension) ?? .data
        let promise = NSFilePromiseProvider(fileType: type.identifier, delegate: self)
        promise.userInfo = PromisedFile(
            path: node.path, item: node.item, connection: connection, batch: promises)
        return promise
    }

    func outlineView(
        _ outlineView: NSOutlineView, draggingSession session: NSDraggingSession, willBeginAt point: NSPoint,
        forItems items: [Any]
    ) {
        dragged = Self.separate(items.compactMap { $0 as? FileNode })
        // The next drag is a transfer of its own.
        promises = PromiseBatch()
    }

    func outlineView(
        _ outlineView: NSOutlineView, draggingSession session: NSDraggingSession, endedAt point: NSPoint,
        operation: NSDragOperation
    ) {
        dragged = []
    }

    func filePromiseProvider(_ provider: NSFilePromiseProvider, fileNameForType type: String) -> String {
        (provider.userInfo as? PromisedFile)?.item.name ?? "file"
    }

    func operationQueue(for provider: NSFilePromiseProvider) -> OperationQueue { .main }

    func filePromiseProvider(
        _ provider: NSFilePromiseProvider, writePromiseTo url: URL,
        completionHandler: @escaping ((any Error)?) -> Void
    ) {
        guard let file = provider.userInfo as? PromisedFile else {
            completionHandler(CocoaError(.fileNoSuchFile))
            return
        }
        // The other app is not going to wait for it until the next time.
        let transfer = file.batch.transfer ?? transfers.begin(
            .download, connection: file.connection, place: url.deletingLastPathComponent().lastPathComponent,
            endsWithApp: true)
        file.batch.transfer = transfer
        let item = transfers.add(file.path, file.item, to: url, existing: .fail, transfer: transfer)
        Task {
            await item.end()
            completionHandler(item.error)
        }
    }

    // MARK: Dropping here

    func outlineView(
        _ outlineView: NSOutlineView, validateDrop info: any NSDraggingInfo, proposedItem item: Any?,
        proposedChildIndex index: Int
    ) -> NSDragOperation {
        guard let root else { return [] }
        // Things go into folders, not between files, as their order is not up to the user.
        var target = item as? FileNode
        if target?.item.isFolder == false { target = target?.parent }
        // There is no telling where that would go.
        if results != nil, target == nil || target === results {
            outlineView.setDropItem(nil, dropChildIndex: NSOutlineViewDropOnItemIndex)
            return []
        }
        if target === root { target = nil }
        outlineView.setDropItem(target, dropChildIndex: NSOutlineViewDropOnItemIndex)
        let folder = (target ?? root).path
        guard canChange(folder) else { return [] }

        if let source = source(of: info) {
            let operation = operation(for: info, from: source)
            guard !source.dragged.isEmpty else { return [] }
            if operation != .copy, !source.dragged.allSatisfy({ source.canChange($0.path.parent()) }) { return [] }
            guard connection?.inCommon(with: source.connection) != nil else { return operation }
            let isPossible = source.dragged.allSatisfy { node in
                node.path.parent() != folder && !folder.isInside(node.path)
            }
            return isPossible ? operation : []
        }
        return info.draggingPasteboard.canReadObject(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) ? .copy : []
    }

    func outlineView(
        _ outlineView: NSOutlineView, acceptDrop info: any NSDraggingInfo, item: Any?, childIndex index: Int
    ) -> Bool {
        guard let connection, let folder = (item as? FileNode ?? root)?.path else { return false }
        if let source = source(of: info) {
            let operation = operation(for: info, from: source)
            guard let origin = source.connection, !operation.isEmpty else { return false }
            if let shared = connection.inCommon(with: origin) {
                move(source.dragged, to: folder, of: shared)
            } else {
                transfers.copy(
                    source.dragged.map { ($0.path, $0.item) }, from: origin, to: folder, on: connection,
                    isMove: operation != .copy)
            }
            return true
        }
        let files = Self.files(on: info.draggingPasteboard)
        upload(files, to: folder)
        return !files.isEmpty
    }

    /// Like in Finder, where servers are like disks: things move within one, but are copied to another
    /// unless the user holds down ⌘.
    private func operation(
        for info: any NSDraggingInfo, from source: FileListViewController
    ) -> NSDragOperation {
        let allowed = info.draggingSourceOperationMask
        if connection?.inCommon(with: source.connection) == nil, allowed.contains(.copy) { return .copy }
        return allowed.contains(.move) ? .move : allowed.intersection(.generic)
    }

    private func source(of info: any NSDraggingInfo) -> FileListViewController? {
        (info.draggingSource as? NSOutlineView)?.delegate as? FileListViewController
    }

    static func files(on pasteboard: NSPasteboard) -> [URL] {
        pasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
    }
}

// MARK: - Cells

final class FileOutlineView: NSOutlineView {
    var onReturn: () -> Void = {}
    var onSpace: () -> Void = {}

    override func keyDown(with event: NSEvent) {
        let isPlain = event.modifierFlags.isDisjoint(with: [.command, .option, .control, .shift])
        switch event.charactersIgnoringModifiers {
        case "\r" where isPlain, "\u{3}" where isPlain: onReturn()
        case " " where isPlain: if !event.isARepeat { onSpace() }
        default: super.keyDown(with: event)
        }
    }
}

private final class TextCell: NSTableCellView {
    init(_ identifier: NSUserInterfaceItemIdentifier) {
        super.init(frame: .zero)
        self.identifier = identifier
        let label = NSTextField(labelWithString: "")
        label.font = .monospacedDigitSystemFont(ofSize: NSFont.systemFontSize - 1, weight: .regular)
        label.textColor = .secondaryLabelColor
        label.lineBreakMode = .byTruncatingTail
        label.translatesAutoresizingMaskIntoConstraints = false
        addSubview(label)
        textField = label
        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }
}

final class NameCell: NSTableCellView, NSTextFieldDelegate {
    var onRename: (String) -> Void = { _ in }
    private var original = ""
    private var isRenaming = false

    init(_ identifier: NSUserInterfaceItemIdentifier) {
        super.init(frame: .zero)
        self.identifier = identifier
        let icon = NSImageView()
        let label = NSTextField(labelWithString: "")
        label.lineBreakMode = .byTruncatingMiddle
        label.cell?.usesSingleLineMode = true
        label.delegate = self
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        for part in [icon, label] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        imageView = icon
        textField = label
        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 16),
            icon.heightAnchor.constraint(equalToConstant: 16),
            label.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func show(_ item: FileItem) {
        endEditing()
        textField?.stringValue = item.name
        textField?.toolTip = item.name
        imageView?.image = FileKinds.icon(for: item)
        alphaValue = item.isHidden ? 0.6 : 1
    }

    /// Selects the name without its extension, as that is usually the part to change.
    func beginEditing(selecting item: FileItem) {
        guard let textField, let window else { return }
        original = textField.stringValue
        isRenaming = true
        textField.isEditable = true
        textField.isSelectable = true
        window.makeFirstResponder(textField)
        let whole = item.name as NSString
        let stem = item.isFolder ? whole : whole.deletingPathExtension as NSString
        textField.currentEditor()?.selectedRange = NSRange(location: 0, length: stem.length)
    }

    private func endEditing() {
        isRenaming = false
        textField?.isEditable = false
        textField?.isSelectable = false
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy command: Selector) -> Bool {
        guard command == #selector(cancelOperation) else { return false }
        isRenaming = false
        textField?.abortEditing()
        textField?.stringValue = original
        endEditing()
        window?.makeFirstResponder(enclosingOutline)
        return true
    }

    func controlTextDidEndEditing(_ notification: Notification) {
        guard isRenaming else { return }
        let name = textField?.stringValue ?? original
        endEditing()
        // The new name shows once the server has agreed to it.
        textField?.stringValue = original
        window?.makeFirstResponder(enclosingOutline)
        onRename(name)
    }

    private var enclosingOutline: NSView? {
        sequence(first: superview, next: { $0?.superview }).first { $0 is NSOutlineView } ?? nil
    }
}
