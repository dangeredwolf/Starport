import AppKit
import Quartz
import StarportCore

/// A window, or a tab, showing one folder on one server.
final class BrowserWindowController: NSWindowController {
    private let app: AppContext
    let browser: Browser
    let files: FileListViewController
    let quickLook: QuickLook
    private let sidebar: SidebarViewController
    private let content: ContentViewController
    private let split = NSSplitViewController()
    private let transfersButton = TransfersButton()
    private var transfersPopover: NSPopover?
    /// `NSApp.windows` may go on listing the window for a while.
    private var isClosed = false
    /// While the user is being asked whether to enter sudo mode.
    private var entering: Task<Connection, any Error>?
    /// Belongs to its sheet.
    private weak var sync: FolderSync?
    private let observers = Observers()
    /// What takes the place of the files because of a search.
    private var shownSearch: MessageView.Content?
    /// For files that came from another app.
    private(set) var offer: OfferBar?

    init(app: AppContext) {
        self.app = app
        browser = Browser(app: app)
        files = FileListViewController(transfers: app.transfers, edits: app.edits)
        quickLook = QuickLook(files: files, cache: app.previews)
        sidebar = SidebarViewController(app: app)
        content = ContentViewController(files: files)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 960, height: 600),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered, defer: true)
        super.init(window: window)

        let sidebarItem = NSSplitViewItem(sidebarWithViewController: sidebar)
        sidebarItem.minimumThickness = 180
        sidebarItem.maximumThickness = 320
        split.addSplitViewItem(sidebarItem)
        let contentItem = NSSplitViewItem(viewController: content)
        contentItem.minimumThickness = 360
        split.addSplitViewItem(contentItem)

        window.contentViewController = split
        window.setContentSize(NSSize(width: 960, height: 600))
        split.splitView.setPosition(210, ofDividerAt: 0)
        window.contentMinSize = NSSize(width: 560, height: 300)
        window.tabbingIdentifier = "Browser"
        window.title = "Starport"
        window.center()
        if Preferences.savesLayout {
            split.splitView.autosaveName = "Browser"
            window.setFrameAutosaveName("Browser")
        }
        window.delegate = self
        // macOS adds and removes items in all toolbars with the same identifier, but not every window has
        // use for a sudo button, or shows the same on it.
        let toolbar = NSToolbar(identifier: "Browser \(UUID().uuidString)")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        window.toolbar = toolbar
        window.toolbarStyle = .unified

        browser.onChange = { [weak self] in self?.update() }
        browser.onContents = { [weak self] items, select in
            guard let self, let folder = browser.folder, let connection = browser.connection else { return }
            await files.show(items, in: folder, of: connection, select: select)
        }
        files.onOpenFolder = { [weak self] in self?.browser.open($0) }
        files.onReveal = { [weak self] folder, select in
            guard let self else { return }
            if folder == browser.folder {
                files.endSearch()
                browser.refresh(select: select)
            } else {
                browser.open(folder, select: select)
            }
        }
        files.onEnterSudo = { [weak self] connection, task in
            guard let self else { throw CancellationError() }
            return try await enterSudo(on: connection, for: task)
        }
        files.onPreview = { [weak self] in self?.previewSelection(nil) }
        files.onSearchEnded = { [weak self] in self?.searchField?.stringValue = "" }
        files.onChange = { [weak self] in
            self?.updateStatus()
            self?.quickLook.selectionChanged()
        }
        sidebar.onOpen = { [weak self] server, folder in
            guard let self else { return }
            let isThere = isReady && folder != nil && browser.folder == folder
                && browser.connection?.server.id == server.id
            if !isThere { browser.open(server, folder: folder) }
        }
        sidebar.onEdit = { [weak self] in self?.edit($0) }
        sidebar.tunnels.onEdit = { [weak self] in self?.edit($0) }
        sidebar.onAdd = { [weak self] in self?.connectToServer(nil) }
        content.pathBar.onOpen = { [weak self] in self?.browser.open($0) }
        content.warning.onAction = { [weak self] in self?.warningAction() }
        content.message.onAction = { [weak self] in self?.messageAction() }
        transfersButton.target = self
        transfersButton.action = #selector(showTransfers)

        observers.observe(AppContext.syncsChanged, from: app) { [weak self] _ in self?.updateTransfersButton() }
        for name in [TransferCenter.didChange, TransferCenter.didProgress] {
            observers.observe(name, from: app.transfers) { [weak self] _ in self?.updateTransfersButton() }
        }
        for name in [EditCenter.didChange, EditCenter.didProgress] {
            observers.observe(name, from: app.edits) { [weak self] _ in self?.updateTransfersButton() }
        }
        for name in [DriveCenter.didChange, DriveCenter.didProgress] {
            observers.observe(name, from: app.drives) { [weak self] _ in self?.updateTransfersButton() }
        }
        observers.observe(TransferCenter.didFail) { [weak self] notification in
            guard let self, let transfer = notification.object as? Transfer else { return }
            guard let connection = transfer.connection else { return }
            if !transfer.denied.isEmpty, connection.canElevate, Self.tab(for: connection) === self {
                Self.redoWithSudo(transfer)
            } else if connection === browser.connection, self.window?.isKeyWindow == true {
                openTransfers()
            }
        }
        updateTransfersButton()
        update()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// The window to ask questions about `connection` in. Opens one if all are closed, as there may
    /// still be files to upload that are open in other apps.
    static func window(for connection: Connection?) -> NSWindow? {
        let browsers = NSApp.windows.compactMap { $0.windowController as? BrowserWindowController }
            .filter { !$0.isClosed }
        if browsers.isEmpty { return (NSApp.delegate as? AppDelegate)?.openWindow()?.window }
        let showing = browsers.filter { $0.browser.connection === connection && connection != nil }
        let candidates = showing.isEmpty ? browsers : showing
        let window = (candidates.first { $0.window?.isMainWindow == true } ?? candidates.first)?.window
        if let window, window.isMiniaturized { window.deminiaturize(nil) }
        return window
    }

    /// The tab that something was started from, as well as one can tell. It may be in sudo mode by now.
    private static func tab(for connection: Connection) -> BrowserWindowController? {
        let tabs = NSApp.windows.compactMap { $0.windowController as? BrowserWindowController }.filter {
            guard !$0.isClosed, let shown = $0.browser.connection else { return false }
            return shown === connection || shown.ordinary === connection
        }
        return tabs.first { $0.window?.isMainWindow == true }
            ?? tabs.first { $0.browser.connection === connection } ?? tabs.first
    }

    static func isShowing(_ connection: Connection) -> Bool {
        NSApp.windows.compactMap { $0.windowController as? BrowserWindowController }
            .contains { !$0.isClosed && $0.browser.connection === connection }
    }

    // MARK: Appearance

    private func update() {
        guard let window else { return }
        if case .ready = browser.state, let connection = browser.connection { files.elevate(to: connection) }
        if let location = browser.location, browser.connection != nil {
            window.title = location.folder.map { $0 == .root ? location.server.title : $0.displayName }
                ?? location.server.title
            window.subtitle = location.folder == nil || location.folder == .root ? "" : location.server.title
        } else {
            window.title = "Starport"
            window.subtitle = ""
        }
        updateSudoButton()
        updateTitleMenu()
        sidebar.show(selected: browser.connection?.server.id, folder: browser.folder)
        content.pathBar.show(browser.folder, on: browser.connection?.server)

        switch browser.state {
        case .empty:
            files.clear()
            content.show(message: .welcome(hasServers: !app.servers.servers.isEmpty))
        case .loading:
            let isEstablished = browser.connection?.isEstablished == true
            let title = browser.location?.server.title ?? ""
            content.show(
                message: .loading(
                    isEstablished ? String(localized: "Loading…") : String(localized: "Connecting to “\(title)”…")))
        case .ready:
            shownSearch = searchMessage
            content.show(message: shownSearch)
        case .failed(let error):
            files.clear()
            var message = MessageView.Content.failure(error, server: browser.location?.server)
            if canRetryWithSudo { message.action = String(localized: "Enter Sudo Mode…") }
            content.show(message: message)
        }
        window.toolbar?.validateVisibleItems()
        updateStatus()
        updateOffer()
    }

    /// Only there in sudo mode, and only to get out of it again.
    private func updateSudoButton() {
        guard let toolbar = window?.toolbar else { return }
        let index = toolbar.items.firstIndex { $0.itemIdentifier == .sudo }
        if browser.connection?.ordinary == nil {
            if let index { toolbar.removeItem(at: index) }
        } else if index == nil {
            let next = toolbar.items.firstIndex { $0.itemIdentifier == .newFolder }
            toolbar.insertItem(withItemIdentifier: .sudo, at: next ?? toolbar.items.count)
        }
    }

    /// Clicking the title with the right mouse button, or the Command key, shows the enclosing
    /// folders, as in Finder. macOS takes care of that for windows that stand for some address.
    private func updateTitleMenu() {
        guard let window else { return }
        guard let folder = browser.folder, let server = browser.connection?.server else {
            window.representedURL = nil
            return
        }
        window.representedURL = URL(string: server.address(of: folder)) ?? URL(string: "sftp:/")
        // Appears next to the title when the mouse rests there.
        window.standardWindowButton(.documentIconButton)?.image =
            PathBar.label(for: folder, on: server, size: 16).1
    }

    @objc private func openEnclosingFolder(_ sender: NSMenuItem) {
        if let folder = sender.representedObject as? RemotePath { browser.open(folder) }
    }

    private func updateStatus() {
        guard case .ready = browser.state else {
            content.pathBar.status = ""
            content.pathBar.isBusy = false
            content.warning.show(nil)
            return
        }
        let message = searchMessage
        if message != shownSearch {
            shownSearch = message
            content.show(message: message)
        }
        let search = files.showsResults ? files.searchState : nil
        content.warning.show(search?.warning, action: warningActionTitle)
        let selected = files.selection.count
        let all = search?.summary ?? Words.items(files.count)
        content.pathBar.status = selected > 0
            ? String(localized: "\(selected.formatted()) of \(all) selected", comment: "“2 of 5 items selected”")
            : all
        content.pathBar.isBusy = browser.isLoading || files.isLoading || files.isWorking
    }

    /// In place of results, as long as there are none.
    private var searchMessage: MessageView.Content? {
        guard files.showsResults, let search = files.searchState, search.hits.isEmpty else { return nil }
        return search.isRunning ? .searching : .noResults(isComplete: search.isComplete)
    }

    /// Whether what the search could not look into is in reach of root.
    private var canSearchWithSudo: Bool {
        files.searchState.map { $0.wasDenied && $0.problem == nil } == true && browser.connection?.canElevate == true
    }

    private var warningActionTitle: String? {
        if files.searchState?.problem != nil { return String(localized: "Try Again") }
        return canSearchWithSudo ? String(localized: "Enter Sudo Mode…") : nil
    }

    private func warningAction() {
        guard canSearchWithSudo else { return files.searchAgain() }
        guard let connection = browser.connection else { return }
        // The search goes on by itself once it can.
        attempt(in: self.isClosed ? nil : self.window) { [self] in
            _ = try await enterSudo(on: connection, for: String(localized: "Searching all folders"))
            if case .ready = browser.state { browser.refresh() }
        }
    }

    private func updateTransfersButton() {
        transfersButton.show(app.transfers, app.edits, app.drives, app.backgroundSyncs)
    }

    private var canRetryWithSudo: Bool {
        guard case .failed(let error as StarportError) = browser.state else { return false }
        return error.kind == .permissionDenied && browser.connection?.canElevate == true
    }

    private func messageAction() {
        switch browser.state {
        case .empty: connectToServer(nil)
        case .loading: browser.stop()
        case .failed where canRetryWithSudo: toggleSudo(nil)
        case .failed: browser.reload()
        case .ready: files.stop()
        }
    }

    // MARK: Files from other apps

    /// Lets the user find a place for them.
    func offer(_ files: [URL], baggage: Staging? = nil) {
        // Whatever is still waiting comes along.
        let waiting = offer?.files ?? []
        let waitingBaggage = offer?.baggage ?? []
        endOffer()
        let bar = OfferBar(
            waiting + files.filter { !waiting.contains($0) },
            baggage: waitingBaggage + (baggage.map { [$0] } ?? []))
        bar.accept.target = self
        bar.accept.action = #selector(acceptOffer)
        bar.decline.target = self
        bar.decline.action = #selector(declineOffer)
        offer = bar
        window?.addTitlebarAccessoryViewController(bar)
        updateOffer()
    }

    private func updateOffer() {
        guard let offer else { return }
        offer.show(folder: isPossible(#selector(upload)) ? window?.title : nil)
    }

    private func endOffer() {
        offer?.removeFromParent()
        offer = nil
    }

    @objc private func acceptOffer() {
        guard let offer, isPossible(#selector(upload)) else { return }
        let baggage = offer.baggage
        files.upload(offer.files, baggage: baggage)
        endOffer()
    }

    @objc private func declineOffer() { endOffer() }

    // MARK: Servers

    @objc func connectToServer(_ sender: Any?) {
        presentServerSheet(ServerSheetController(editing: nil, in: app.servers))
    }

    /// Links can come from anywhere, so nothing connects to a server that was not saved before the user
    /// has seen where they lead.
    func openLink(to server: SavedServer) {
        if app.servers[server.id] != nil {
            browser.open(server)
        } else {
            presentServerSheet(ServerSheetController(connectingTo: server, in: app.servers))
        }
    }

    private func edit(_ server: SavedServer) {
        presentServerSheet(ServerSheetController(editing: server, in: app.servers))
    }

    @objc func importBookmarks(_ sender: Any?) {
        split.presentAsSheet(ImportSheetController(servers: app.servers))
    }

    @objc func newTunnel(_ sender: Any?) { edit(nil as SavedTunnel?) }

    private func edit(_ tunnel: SavedTunnel?) {
        split.presentAsSheet(TunnelSheetController(tunnel, tunnels: app.tunnels))
    }

    private func finish(_ server: SavedServer, keep: Bool, isEditing: Bool) {
        do {
            if keep { try app.servers.save(server) }
        } catch {
            if let window { NSAlert(error: error).beginSheetModal(for: window) }
        }
        if !isEditing || browser.location?.server.id == server.id { browser.open(server) }
    }

    private func presentServerSheet(_ sheet: ServerSheetController) {
        sheet.onDone = { [weak self] server, keep in
            guard let self else { return }
            let isEditing = sheet.isEditing
            // Nothing to ask about most of the time, and then the list is up to date right away.
            guard keep, app.servers.asksBeforeChanging(server.id, to: server) else {
                return finish(server, keep: keep, isEditing: isEditing)
            }
            Task {
                do {
                    guard try await app.servers.mayChange(server.id, to: server, asking: app.dialogs) else {
                        // With what was entered, which may have been a lot.
                        return edit(server)
                    }
                    finish(server, keep: keep, isEditing: isEditing)
                } catch {
                    if let window { await NSAlert(error: error).beginSheetModal(for: window) }
                }
            }
        }
        split.presentAsSheet(sheet)
    }

    // MARK: Transfers

    @objc func showTransfers(_ sender: Any?) {
        if let transfersPopover, transfersPopover.isShown {
            transfersPopover.close()
        } else {
            openTransfers()
        }
    }

    private func openTransfers() {
        guard transfersPopover?.isShown != true, transfersButton.window != nil else { return }
        let popover = NSPopover()
        popover.behavior = .semitransient
        popover.contentViewController = TransfersViewController(app: app) { [weak self] sync in
            self?.restoreSync(sync)
        }
        // preferredEdge is in the positioning view's coordinates; NSButton is flipped, so the
        // visual bottom is maxY there.
        let bottomEdge: NSRectEdge = transfersButton.isFlipped ? .maxY : .minY
        popover.show(relativeTo: transfersButton.bounds, of: transfersButton, preferredEdge: bottomEdge)
        transfersPopover = popover
    }
}

// MARK: - Commands

extension BrowserWindowController: NSMenuItemValidation, NSToolbarItemValidation {
    @objc func goBack(_ sender: Any?) { browser.goBack() }
    @objc func goForward(_ sender: Any?) { browser.goForward() }
    @objc func goUp(_ sender: Any?) { browser.goUp() }
    @objc func goHome(_ sender: Any?) { browser.goHome() }
    @objc func refresh(_ sender: Any?) {
        guard case .ready = browser.state else { return browser.reload() }
        browser.refresh()
        files.searchAgain()
    }
    @objc func stopLoading(_ sender: Any?) {
        browser.stop()
        files.stop()
    }

    @objc func goToFolder(_ sender: Any?) {
        guard let window, let current = browser.folder else { return }
        let alert = NSAlert()
        alert.messageText = String(localized: "Go to Folder")
        let field = NSTextField(string: current.text)
        field.frame = NSRect(x: 0, y: 0, width: 300, height: 24)
        alert.accessoryView = field
        alert.window.initialFirstResponder = field
        alert.addButton(withTitle: String(localized: "Go"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [browser] response in
            let text = field.stringValue.trimmingCharacters(in: .whitespaces)
            guard response == .alertFirstButtonReturn, !text.isEmpty else { return }
            let isAbsolute = text.hasPrefix("/")
            browser.open(isAbsolute ? RemotePath(text) : current.child(name: Data(text.utf8)))
        }
    }

    @objc func openSelection(_ sender: Any?) { files.openTargets() }
    @objc func showOriginal(_ sender: Any?) { files.showOriginal() }
    @objc func showEnclosing(_ sender: Any?) { files.showEnclosing() }

    @objc func previewSelection(_ sender: Any?) {
        if isPossible(#selector(previewSelection)) { quickLook.toggle() }
    }

    /// What is selected, or else the folder.
    @objc func showInFinder(_ sender: Any?) {
        guard let connection = browser.connection, isPossible(#selector(showInFinder)) else { return }
        let (paths, folder) = (files.targets.map(\.path), browser.folder)
        attempt(in: self.window) { [app] in
            try await app.drives.reveal(paths, in: folder, on: connection)
        }
    }

    /// The selected folders, or else the one that is shown.
    @objc func openInFolderEditor(_ sender: Any?) {
        guard let connection = browser.connection, let editor = Editors.folderEditor else { return }
        let folders = targetFolders
        attempt(in: self.window) { [app] in
            try await app.drives.open(folders, on: connection, with: editor)
        }
    }

    /// The same ones. If all of them are in the sidebar already, takes them out of there.
    @objc func togglePin(_ sender: Any?) {
        guard let connection = browser.connection, isPossible(#selector(togglePin)) else { return }
        let folders = targetFolders
        if arePinned(folders) { return app.servers.unpin(folders, on: connection.server.id) }
        do {
            try app.servers.pin(folders, on: connection.server)
        } catch {
            if let window { NSAlert(error: error).beginSheetModal(for: window) }
        }
    }

    private func arePinned(_ folders: [RemotePath]) -> Bool {
        guard let server = browser.connection?.server else { return false }
        return !folders.isEmpty && folders.allSatisfy { app.servers.isPinned($0, on: server.id) }
    }

    private var targetFolders: [RemotePath] {
        let targets = files.targets
        if targets.isEmpty { return browser.folder.map { [$0] } ?? [] }
        return targets.filter(\.item.isFolder).map(\.path)
    }

    @objc func openShell(_ sender: Any?) {
        guard let server = browser.connection?.server else { return }
        attempt(in: self.window) { [app] in try await Terminals.open(server, in: app) }
    }

    // For the items of `OpenWithMenu`, which come with the app they stand for.

    @objc func openWith(_ sender: NSMenuItem) {
        files.openTargets(with: sender.representedObject as? URL)
    }

    @objc func alwaysOpenWith(_ sender: NSMenuItem) {
        alwaysOpen(with: sender.representedObject as? URL)
    }

    @objc func openWithOther(_ sender: Any?) {
        chooseApp { [files] in files.openTargets(with: $0) }
    }

    @objc func alwaysOpenWithOther(_ sender: Any?) {
        chooseApp { [weak self] in self?.alwaysOpen(with: $0) }
    }

    private func alwaysOpen(with app: URL?) {
        for file in files.filesToOpen { Editors.choose(app, for: file) }
        files.openTargets(with: app)
    }

    private func chooseApp(_ done: @escaping (URL) -> Void) {
        guard let window else { return }
        let panel = NSOpenPanel()
        panel.directoryURL = URL(filePath: "/Applications")
        panel.allowedContentTypes = [.application]
        panel.prompt = String(localized: "Open")
        panel.beginSheetModal(for: window) { response in
            if response == .OK, let app = panel.url { done(app) }
        }
    }

    @objc func newFolder(_ sender: Any?) { files.newFolder() }
    @objc func newSymlink(_ sender: Any?) { files.newSymlink() }
    @objc func newVault(_ sender: Any?) { files.newVault() }

    @objc func lockVault(_ sender: Any?) {
        guard let vault = browser.openVault else { return }
        browser.connection?.lockVault(vault)
        browser.open(vault)
    }

    @objc func renameSelection(_ sender: Any?) { files.renameSelected() }
    @objc func showInfo(_ sender: Any?) { files.showInfo() }
    @objc func deleteSelection(_ sender: Any?) { files.deleteTargets() }
    @objc func download(_ sender: Any?) { files.downloadTargets(to: nil) }

    @objc func downloadTo(_ sender: Any?) {
        guard let window else { return }
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.canCreateDirectories = true
        panel.prompt = String(localized: "Download")
        panel.beginSheetModal(for: window) { [files] response in
            if response == .OK, let folder = panel.url { files.downloadTargets(to: folder) }
        }
    }

    @objc func upload(_ sender: Any?) {
        guard let window else { return }
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = true
        panel.prompt = String(localized: "Upload")
        panel.beginSheetModal(for: window) { [files] response in
            if response == .OK { files.upload(panel.urls) }
        }
    }

    /// The folder that is shown. Not as root: files would then belong to somebody else.
    private var syncPlace: SyncPlace? {
        guard isReady, let connection = browser.connection, connection.ordinary == nil, let folder = browser.folder,
            !connection.isTopList(folder) else { return nil }
        return SyncPlace(connection: connection, folder: folder)
    }

    @objc func synchronize(_ sender: Any?) {
        guard let place = syncPlace else { return }
        var others: [SyncPlace] = []
        // What other tabs show is most likely what it should be the same as.
        for case let tab as BrowserWindowController in NSApp.windows.map(\.windowController) where !tab.isClosed {
            guard let other = tab.syncPlace, !(other == place), !others.contains(where: { $0 == other }) else { continue }
            others.append(other)
        }
        presentSync(FolderSync(place, others: others, app: app))
    }

    private func presentSync(_ sync: FolderSync) {
        self.sync = sync
        let sheet = SyncSheetController(sync)
        sheet.onMinimize = { [weak self, weak sync] in
            guard let self, let sync else { return }
            // Closing this tab must no longer stop the job.
            self.sync = nil
            sync.onChange = { [weak app] in app?.updateSyncs() }
            sync.onProgress = sync.onChange
            app.backgroundSyncs.insert(sync, at: 0)
        }
        split.presentAsSheet(sheet)
    }

    func restoreSync(_ sync: FolderSync) {
        guard !isClosed, window?.attachedSheet == nil,
            let index = app.backgroundSyncs.firstIndex(where: { $0 === sync }) else { return }
        transfersPopover?.close()
        app.backgroundSyncs.remove(at: index)
        presentSync(sync)
    }

    @objc func paste(_ sender: Any?) {
        files.upload(FileListViewController.files(on: .general))
    }

    @objc func copyPath(_ sender: Any?) {
        let paths = files.targets.map(\.path.text)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(paths.joined(separator: "\n"), forType: .string)
    }

    /// Only opens the menu with these. Being an action lets it be validated.
    @objc func showLinks(_ sender: Any?) {}
    @objc func copyLink(_ sender: NSMenuItem) { files.copyLink(hours: sender.tag) }

    /// Only opens the menu with these, like `showLinks`.
    @objc func showHashes(_ sender: Any?) {}
    @objc func calculateHashes(_ sender: NSMenuItem) { files.calculateHashes(hashAlgorithms()[sender.tag]) }

    @objc func toggleHiddenFiles(_ sender: Any?) { Preferences.showsHiddenFiles.toggle() }
    @objc func toggleFoldersOnTop(_ sender: Any?) { Preferences.foldersOnTop.toggle() }

    @objc func toggleSudo(_ sender: Any?) {
        guard let connection = browser.connection, let window else { return }
        if connection.ordinary != nil {
            Task {
                guard await SudoSheet.confirmExit(from: connection, transfers: app.transfers, in: window),
                    !isClosed, browser.connection === connection else { return }
                browser.exitSudo()
            }
            return
        }
        guard connection.canElevate else { return }
        attempt(in: self.isClosed ? nil : window) { [self] in
            _ = try await enterSudo(on: connection, for: nil)
            if case .ready = browser.state { browser.refresh() }
        }
    }

    /// Asks to enter sudo mode in this tab, which then stays in it, and returns the connection of that.
    /// Does not ask if it is in sudo mode already. `connection` is the ordinary one.
    private func enterSudo(on connection: Connection, for reason: String?) async throws -> Connection {
        // One answer is enough for everything that was refused at the same time.
        if let entering { return try await entering.value }
        if let current = browser.connection, current.ordinary === connection { return current }
        guard !isClosed, browser.connection === connection, let window else { throw CancellationError() }
        let task = Task {
            let elevated = try await SudoSheet.ask(connection, in: window, for: reason)
            guard !isClosed, browser.enterSudo(elevated) else {
                elevated.close()
                throw CancellationError()
            }
            return elevated
        }
        entering = task
        defer { entering = nil }
        return try await task.value
    }

    /// For something that did not come from the list of files. If no tab shows that server any more, there
    /// will be a new one, showing `folder`, as sudo mode always belongs to one.
    static func enterSudo(
        on connection: Connection, at folder: RemotePath?, for reason: String
    ) async throws -> Connection {
        if let tab = tab(for: connection) { return try await tab.enterSudo(on: connection, for: reason) }
        guard let tab = (NSApp.delegate as? AppDelegate)?.openWindow() else { throw CancellationError() }
        tab.browser.open(connection.server, folder: folder)
        return try await tab.enterSudo(on: connection, for: reason)
    }

    /// Asks to enter sudo mode for what the server did not permit, and then goes on with that.
    static func redoWithSudo(_ transfer: Transfer) {
        guard let connection = transfer.connection else { return }
        attempt(in: Self.window(for: connection)) {
            let elevated = try await enterSudo(
                on: connection, at: transfer.denied.first?.changes, for: transfer.deniedTask)
            tab(for: connection)?.app.transfers.redoDenied(of: transfer, on: elevated)
        }
    }

    @objc func disconnect(_ sender: Any?) {
        if let connection = browser.connection { app.connections.close(connection.ordinary ?? connection) }
    }

    @objc func search(_ sender: NSSearchField) { files.searchText = sender.stringValue }

    @objc func focusSearch(_ sender: Any?) {
        searchItem?.beginSearchInteraction()
    }

    private var searchItem: NSSearchToolbarItem? {
        window?.toolbar?.items.first { $0.itemIdentifier == .search } as? NSSearchToolbarItem
    }

    private var searchField: NSSearchField? { searchItem?.searchField }

    @objc override func newWindowForTab(_ sender: Any?) {
        let controller = (NSApp.delegate as? AppDelegate)?.makeWindow(app)
        if let tab = controller?.window { window?.addTabbedWindow(tab, ordered: .above) }
        controller?.showWindow(sender)
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        switch item.action {
        case #selector(toggleSudo):
            item.title = browser.connection?.ordinary == nil
                ? String(localized: "Enter Sudo Mode…") : String(localized: "Exit Sudo Mode…")
            item.isHidden = !isPossible(item.action)
        case #selector(toggleHiddenFiles): item.state = Preferences.showsHiddenFiles ? .on : .off
        case #selector(toggleFoldersOnTop): item.state = Preferences.foldersOnTop ? .on : .off
        case #selector(openInFolderEditor):
            let editor = Editors.folderEditor
            item.title = editor.map { String(localized: "Open in \(Editors.name(of: $0))") }
                ?? String(localized: "Open in Editor")
            return editor != nil && isPossible(item.action)
        case #selector(togglePin):
            item.title = arePinned(targetFolders)
                ? String(localized: "Unpin from Sidebar") : String(localized: "Pin to Sidebar")
        case #selector(showOriginal), #selector(showEnclosing):
            if item.menu === files.outline.menu { item.isHidden = !isPossible(item.action) }
        case #selector(showLinks):
            // Most servers have none.
            item.isHidden = browser.connection?.session.supportsLinks() != true
        case #selector(paste):
            return isReady && files.canAdd && !FileListViewController.files(on: .general).isEmpty
        default: break
        }
        return isPossible(item.action)
    }

    func validateToolbarItem(_ item: NSToolbarItem) -> Bool { isPossible(item.action) }

    private var isReady: Bool {
        if case .ready = browser.state { true } else { false }
    }

    func isPossible(_ action: Selector?) -> Bool {
        switch action {
        case #selector(goBack): browser.canGoBack
        case #selector(goForward): browser.canGoForward
        case #selector(goUp): browser.canGoUp
        case #selector(goHome), #selector(refresh): browser.location != nil
        case #selector(toggleSudo): browser.connection?.offersSudo == true || browser.connection?.ordinary != nil
        case #selector(disconnect): browser.connection != nil
        case #selector(openShell): browser.connection.map { Terminals.canOpen($0.server) } ?? false
        case #selector(stopLoading): browser.isLoading || files.isLoading || files.isWorking
        case #selector(showInFinder): browser.connection?.ordinary == nil && isReady && browser.connection?.isEstablished == true
        case #selector(openInFolderEditor):
            browser.connection?.ordinary == nil && isReady && browser.connection?.isEstablished == true && !targetFolders.isEmpty
        case #selector(togglePin): isReady && !targetFolders.isEmpty
        case #selector(goToFolder): browser.folder != nil
        case #selector(synchronize): syncPlace != nil
        case #selector(newFolder), #selector(upload): isReady && files.canAdd
        case #selector(newSymlink): isReady && files.canAdd && browser.connection?.session.supportsSymlinks() == true
        // There cannot be one in another.
        case #selector(newVault): isReady && files.canAdd && browser.openVault == nil
        case #selector(lockVault): browser.openVault != nil
        case #selector(showOriginal): isReady && files.canShowOriginal
        case #selector(showLinks), #selector(copyLink): isReady && files.canCopyLink
        case #selector(showHashes), #selector(calculateHashes): isReady && files.canCalculateHashes
        case #selector(showEnclosing): isReady && files.canShowEnclosing
        case #selector(renameSelection): isReady && files.targets.count == 1 && files.canChangeTargets
        case #selector(deleteSelection): isReady && !files.targets.isEmpty && files.canChangeTargets
        case #selector(openWith), #selector(alwaysOpenWith), #selector(openWithOther),
            #selector(alwaysOpenWithOther):
            isReady && !files.filesToOpen.isEmpty
        case #selector(previewSelection): QuickLook.isOpen || isReady && !files.targets.isEmpty
        case #selector(openSelection), #selector(download), #selector(downloadTo), #selector(copyPath),
            #selector(showInfo):
            isReady && !files.targets.isEmpty
        default: true
        }
    }
}

extension BrowserWindowController: NSWindowDelegate {
    func window(_ window: NSWindow, shouldPopUpDocumentPathMenu menu: NSMenu) -> Bool {
        guard let folder = browser.folder, let server = browser.connection?.server else { return false }
        menu.removeAllItems()
        for folder in folder.ancestry.reversed() {
            let (title, icon) = PathBar.label(for: folder, on: server, size: 16)
            let item = menu.addItem(withTitle: title, action: #selector(openEnclosingFolder), keyEquivalent: "")
            item.target = self
            item.representedObject = folder
            item.image = icon
        }
        return true
    }

    /// There is no file behind the icon in the title that could be dropped somewhere.
    func window(
        _ window: NSWindow, shouldDragDocumentWith event: NSEvent, from dragImageLocation: NSPoint,
        with pasteboard: NSPasteboard
    ) -> Bool { false }

    func windowWillClose(_ notification: Notification) {
        isClosed = true
        files.endSearch()
        browser.exitSudo(reload: false, stopsTransfers: false)
        sync?.stop()
        endOffer()
        quickLook.close()
        browser.stop()
        (NSApp.delegate as? AppDelegate)?.closed(self)
    }
}

// MARK: - Quick Look

/// The panel asks everyone from the first responder up, but only ever on the main thread.
extension BrowserWindowController {
    nonisolated override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }

    nonisolated override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated { quickLook.begin(panel) }
    }

    nonisolated override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated { quickLook.end() }
    }
}

// MARK: - Toolbar

private extension NSToolbarItem.Identifier {
    static let sudo = Self("sudo")
    static let navigation = Self("navigation")
    static let newFolder = Self("newFolder")
    static let upload = Self("upload")
    static let download = Self("download")
    static let refresh = Self("refresh")
    static let transfers = Self("transfers")
    static let search = Self("search")
}

extension BrowserWindowController: NSToolbarDelegate {
    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [
            .toggleSidebar, .sidebarTrackingSeparator, .navigation, .flexibleSpace, .newFolder, .upload,
            .download, .space, .transfers, .search,
        ]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar) + [.refresh, .sudo]
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier, willBeInsertedIntoToolbar: Bool
    ) -> NSToolbarItem? {
        switch id {
        case .navigation:
            let back = button(.init("back"), "Back", "chevron.backward", #selector(goBack))
            let forward = button(.init("forward"), "Forward", "chevron.forward", #selector(goForward))
            let group = NSToolbarItemGroup(itemIdentifier: id)
            group.label = String(localized: "Back/Forward")
            group.subitems = [back, forward]
            group.isNavigational = true
            return group
        case .sudo: return button(id, "Exit Sudo Mode…", "shield.fill", #selector(toggleSudo))
        case .newFolder: return button(id, "New Folder", "folder.badge.plus", #selector(newFolder))
        case .upload: return button(id, "Upload", "arrow.up.to.line", #selector(upload))
        case .download: return button(id, "Download", "arrow.down.to.line", #selector(download))
        case .refresh: return button(id, "Refresh", "arrow.clockwise", #selector(refresh))
        case .transfers:
            let item = NSToolbarItem(itemIdentifier: id)
            item.label = String(localized: "Transfers")
            item.toolTip = String(localized: "Transfers")
            item.view = transfersButton
            return item
        case .search:
            let item = NSSearchToolbarItem(itemIdentifier: id)
            item.label = String(localized: "Search")
            item.searchField.placeholderString = String(localized: "Search")
            item.searchField.target = self
            item.searchField.action = #selector(search)
            return item
        default: return nil
        }
    }

    private func button(
        _ id: NSToolbarItem.Identifier, _ label: LocalizedStringResource, _ symbol: String, _ action: Selector
    ) -> NSToolbarItem {
        let label = String(localized: label)
        let item = NSToolbarItem(itemIdentifier: id)
        item.label = label
        item.toolTip = label
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
        item.isBordered = true
        item.target = self
        item.action = action
        return item
    }
}

/// Shows how far along things are, and whether something went wrong.
final class TransfersButton: NSButton {
    private let bar = NSProgressIndicator()

    init() {
        super.init(frame: NSRect(x: 0, y: 0, width: 36, height: 28))
        bezelStyle = .toolbar
        setAccessibilityLabel(String(localized: "Transfers"))
        bar.style = .bar
        bar.controlSize = .mini
        bar.maxValue = 1
        bar.isIndeterminate = false
        bar.isHidden = true
        bar.translatesAutoresizingMaskIntoConstraints = false
        addSubview(bar)
        NSLayoutConstraint.activate([
            bar.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 7),
            bar.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -7),
            bar.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -1),
        ])
        setSymbol("arrow.up.arrow.down.circle")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private func setSymbol(_ name: String) {
        image = NSImage(systemSymbolName: name, accessibilityDescription: String(localized: "Transfers"))
    }

    func show(_ center: TransferCenter, _ edits: EditCenter, _ drives: DriveCenter, _ syncs: [FolderSync]) {
        let statuses = drives.statuses
        let active = center.active.map(\.progress.totals) + edits.edits.compactMap { $0.job?.totals() }
            + statuses.compactMap(\.totals)
        let running = syncs.filter { $0.stage == .working }
        let count = active.count + running.count
        bar.isHidden = count == 0
        let transfers = (overallProgress(all: active).fraction ?? 0) * Double(active.count)
        let synchronized = running.reduce(0.0) { $0 + ($1.fraction ?? 0) }
        bar.doubleValue = (transfers + synchronized) / Double(max(1, count))
        let hasProblems = center.transfers.contains(where: \.needsAttention)
            || edits.edits.contains(where: \.needsAttention) || statuses.contains(where: \.isProblem)
            || syncs.contains(where: { $0.outcome == .failure || $0.outcome == .incomplete })
        setSymbol(hasProblems ? "exclamationmark.arrow.triangle.2.circlepath" : "arrow.up.arrow.down.circle")
        toolTip = count == 0
            ? String(localized: "Transfers") : String(localized: "\(count) active", comment: "Transfers")
    }
}
