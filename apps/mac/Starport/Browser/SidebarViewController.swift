import AppKit
import StarportCore

/// The saved servers, each with the folders that are pinned there, and any others that are in use.
final class SidebarViewController: NSViewController {
    private let app: AppContext
    private let outline = NSOutlineView()
    private let observers = Observers()
    let tunnels: TunnelListController
    private var rows: [Row] = []
    private var selected: SavedServer.ID?
    private var selectedFolder: RemotePath?
    /// Ignore selection changes that the user did not make.
    private var isUpdating = false

    /// Without a folder, wherever the server starts.
    var onOpen: (SavedServer, RemotePath?) -> Void = { _, _ in }
    var onEdit: (SavedServer) -> Void = { _ in }
    var onAdd: () -> Void = {}

    /// The outline tells its items apart by their identity.
    fileprivate final class Row {
        let server: SavedServer
        /// Set for one that is pinned.
        let folder: RemotePath?

        init(_ server: SavedServer, _ folder: RemotePath? = nil) {
            self.server = server
            self.folder = folder
        }
    }

    init(app: AppContext) {
        self.app = app
        tunnels = TunnelListController(app: app)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let column = NSTableColumn(identifier: .init("server"))
        outline.addTableColumn(column)
        outline.outlineTableColumn = column
        outline.headerView = nil
        outline.style = .sourceList
        outline.rowSizeStyle = .default
        outline.floatsGroupRows = false
        outline.indentationPerLevel = 0
        outline.dataSource = self
        outline.delegate = self
        outline.target = self
        outline.action = #selector(clicked)
        outline.setAccessibilityLabel(String(localized: "Servers"))
        outline.menu = NSMenu()
        outline.menu?.delegate = self
        outline.registerForDraggedTypes([Self.dragged])
        let scroll = NSScrollView()
        scroll.documentView = outline
        scroll.hasVerticalScroller = true
        scroll.drawsBackground = false

        let add = NSButton(
            title: String(localized: "Connect to Server…"),
            image: NSImage(systemSymbolName: "plus", accessibilityDescription: nil)!,
            target: self, action: #selector(add))
        add.isBordered = false
        add.imagePosition = .imageLeading
        add.contentTintColor = .secondaryLabelColor
        add.font = .systemFont(ofSize: NSFont.smallSystemFontSize)

        view = NSView()
        addChild(tunnels)
        // Without any tunnels, the servers get their place as well.
        let lists = NSStackView(views: [scroll, tunnels.view])
        lists.orientation = .vertical
        lists.distribution = .fill
        lists.spacing = 0
        scroll.setContentHuggingPriority(.defaultLow, for: .vertical)
        for part in [lists, add] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            lists.topAnchor.constraint(equalTo: view.topAnchor),
            lists.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            lists.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            lists.bottomAnchor.constraint(equalTo: add.topAnchor, constant: -8),
            scroll.widthAnchor.constraint(equalTo: lists.widthAnchor),
            tunnels.view.widthAnchor.constraint(equalTo: lists.widthAnchor),
            add.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 16),
            add.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -8),
            add.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -12),
        ])
        for (name, object) in [
            (ServerList.didChange, app.servers), (Connections.didChange, app.connections),
            (Connection.didChangeState, nil),
        ] as [(Notification.Name, AnyObject?)] {
            observers.observe(name, from: object) { [weak self] _ in self?.reload() }
        }
        reload()
    }

    /// Marks the folder if it is pinned, or else its server.
    func show(selected id: SavedServer.ID?, folder: RemotePath?) {
        guard selected != id || selectedFolder != folder else { return }
        selected = id
        selectedFolder = folder
        if isViewLoaded { updateSelection() }
    }

    private func reload() {
        let saved = app.servers.servers
        let temporary = app.connections.all.map(\.server).filter { app.servers[$0.id] == nil }
        rows = (saved + temporary).flatMap { server in
            [Row(server)] + app.servers.pinned(on: server.id).map { Row(server, $0) }
        }
        isUpdating = true
        outline.reloadData()
        outline.expandItem(Self.group)
        isUpdating = false
        updateSelection()
    }

    private func updateSelection() {
        isUpdating = true
        defer { isUpdating = false }
        let index = rows.firstIndex { $0.server.id == selected && $0.folder != nil && $0.folder == selectedFolder }
            ?? rows.firstIndex { $0.server.id == selected }
        // The first row is the heading.
        outline.selectRowIndexes(index.map { [$0 + 1] } ?? [], byExtendingSelection: false)
    }

    private static let group = String(localized: "Servers") as NSString

    private var clickedRow: Row? {
        rows.indices.contains(outline.clickedRow - 1) ? rows[outline.clickedRow - 1] : nil
    }

    private var clickedServer: SavedServer? { clickedRow?.server }

    // MARK: Rearranging

    /// The identity of a server on its way to another place in the list.
    private static let dragged = NSPasteboard.PasteboardType("com.dangeredwolf.starport.server")

    private func draggedServer(_ info: any NSDraggingInfo) -> SavedServer.ID? {
        let id = info.draggingPasteboard.string(forType: Self.dragged).flatMap(UUID.init)
        return id.flatMap { app.servers[$0] }?.id
    }

    /// How many of the saved servers are above `point`. Those are never apart from their pinned folders.
    private func gap(at point: NSPoint) -> Int {
        app.servers.servers.count { server in
            let places = rows.indices.filter { rows[$0].server.id == server.id }
            // The first row is the heading.
            let area = places.reduce(NSRect.null) { $0.union(outline.rect(ofRow: $1 + 1)) }
            return area.midY < point.y
        }
    }

    // MARK: Commands

    /// Also when the row is already selected, to get back to where the server starts.
    @objc private func clicked() {
        if let row = clickedRow, row.folder == nil, outline.clickedRow == outline.selectedRow {
            onOpen(row.server, nil)
        }
    }

    @objc private func add() { onAdd() }

    @objc private func openClicked() {
        if let row = clickedRow { onOpen(row.server, row.folder) }
    }

    @objc private func openInNewTab() {
        guard let row = clickedRow, let window = view.window,
            let controller = (NSApp.delegate as? AppDelegate)?.makeWindow(app)
        else { return }
        window.addTabbedWindow(controller.window!, ordered: .above)
        controller.showWindow(nil)
        controller.browser.open(row.server, folder: row.folder)
    }

    @objc private func showClickedInFinder() {
        guard let row = clickedRow, let connection = app.connections[row.server.id] else { return }
        attempt(in: self.view.window) { [app] in
            try await app.drives.reveal([], in: row.folder, on: connection)
        }
    }

    @objc private func openClickedInEditor() {
        guard let row = clickedRow, let connection = app.connections[row.server.id], let editor = Editors.folderEditor
        else { return }
        attempt(in: self.view.window) { [app] in
            // Few people want all of a computer in there.
            let folder = if let folder = row.folder { folder } else { try await connection.startFolder() }
            try await app.drives.open([folder], on: connection, with: editor)
        }
    }

    /// Works without a connection as well, as `ssh` makes its own.
    @objc private func openClickedShell() {
        guard let server = clickedServer else { return }
        attempt(in: self.view.window) { [app] in try await Terminals.open(server, in: app) }
    }

    @objc private func editClicked() { clickedServer.map(onEdit) }

    @objc private func chooseIcon(_ item: NSMenuItem) {
        changeClicked { $0.chosenIcon = item.representedObject as? ServerIcon }
    }

    @objc private func chooseIconColor(_ item: NSMenuItem) {
        changeClicked { $0.chosenColor = item.representedObject as? ServerColor }
    }

    private func changeClicked(_ change: (inout SavedServer) -> Void) {
        guard var server = clickedServer.flatMap({ app.servers[$0.id] }) else { return }
        change(&server)
        do { try app.servers.save(server) } catch { NSAlert(error: error).runModal() }
    }

    @objc private func disconnectClicked() {
        clickedServer.flatMap { app.connections[$0.id] }.map(app.connections.close)
    }

    @objc private func unpinClicked() {
        if let row = clickedRow, let folder = row.folder { app.servers.unpin([folder], on: row.server.id) }
    }

    @objc private func removeClicked() {
        guard let server = clickedServer, let window = view.window else { return }
        let alert = NSAlert()
        alert.messageText = String(localized: "Remove “\(server.title)” from the sidebar?")
        if app.drives.hasLeftovers(server) {
            alert.informativeText = String(
                localized: "Some changes in its drive haven't been uploaded. They stay on this Mac until you add the server again.")
        }
        alert.addButton(withTitle: String(localized: "Remove"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [app] response in
            guard response == .alertFirstButtonReturn else { return }
            Task {
                do {
                    guard try await app.servers.mayChange(server.id, to: nil, asking: app.dialogs) else { return }
                    app.connections[server.id].map(app.connections.close)
                    try app.servers.remove(server.id)
                } catch {
                    NSAlert(error: error).runModal()
                }
            }
        }
    }
}

extension SidebarViewController: NSOutlineViewDataSource, NSOutlineViewDelegate, NSMenuDelegate {
    func outlineView(_ outlineView: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
        item == nil ? 1 : rows.count
    }

    func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        item == nil ? Self.group : rows[index]
    }

    /// Only what is saved has a place of its own, and pinned folders stay with their server.
    func outlineView(_ outlineView: NSOutlineView, pasteboardWriterForItem item: Any) -> (any NSPasteboardWriting)? {
        guard let row = item as? Row, row.folder == nil, app.servers[row.server.id] != nil else { return nil }
        let dragged = NSPasteboardItem()
        dragged.setString(row.server.id.uuidString, forType: Self.dragged)
        return dragged
    }

    func outlineView(
        _ outlineView: NSOutlineView, validateDrop info: any NSDraggingInfo, proposedItem item: Any?,
        proposedChildIndex index: Int
    ) -> NSDragOperation {
        guard draggedServer(info) != nil else { return [] }
        let gap = gap(at: outlineView.convert(info.draggingLocation, from: nil))
        let servers = app.servers.servers
        // Those that are only in use for now stay at the end.
        let next = gap < servers.count
            ? rows.firstIndex { $0.server.id == servers[gap].id }
            : rows.firstIndex { app.servers[$0.server.id] == nil }
        outlineView.setDropItem(Self.group, dropChildIndex: next ?? rows.count)
        return .move
    }

    func outlineView(
        _ outlineView: NSOutlineView, acceptDrop info: any NSDraggingInfo, item: Any?, childIndex index: Int
    ) -> Bool {
        guard let id = draggedServer(info), let old = app.servers.servers.firstIndex(where: { $0.id == id }) else {
            return false
        }
        let gap = gap(at: outlineView.convert(info.draggingLocation, from: nil))
        do { try app.servers.move(id, to: gap > old ? gap - 1 : gap) } catch {
            NSAlert(error: error).runModal()
            return false
        }
        return true
    }

    func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool { isGroup(item) }
    func outlineView(_ outlineView: NSOutlineView, isGroupItem item: Any) -> Bool { isGroup(item) }
    func outlineView(_ outlineView: NSOutlineView, shouldSelectItem item: Any) -> Bool { !isGroup(item) }
    func outlineView(_ outlineView: NSOutlineView, shouldShowOutlineCellForItem item: Any) -> Bool { false }
    func outlineView(_ outlineView: NSOutlineView, shouldCollapseItem item: Any) -> Bool { false }

    private func isGroup(_ item: Any) -> Bool { item as? NSString === Self.group }

    func outlineView(_ outlineView: NSOutlineView, viewFor column: NSTableColumn?, item: Any) -> NSView? {
        if isGroup(item) {
            let id = NSUserInterfaceItemIdentifier("heading")
            if let view = outlineView.makeView(withIdentifier: id, owner: nil) { return view }
            let cell = NSTableCellView()
            cell.identifier = id
            let label = NSTextField(labelWithString: Self.group as String)
            label.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(label)
            cell.textField = label
            NSLayoutConstraint.activate([
                label.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 2),
                label.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            ])
            return cell
        }
        guard let row = item as? Row else { return nil }
        let id = row.server.id
        let reuse = NSUserInterfaceItemIdentifier("server")
        let cell = outlineView.makeView(withIdentifier: reuse, owner: nil) as? ServerCell ?? ServerCell(reuse)
        cell.show(row, isConnected: app.connections[id]?.isEstablished == true)
        cell.onDisconnect = { [app] in app.connections[id].map(app.connections.close) }
        return cell
    }

    func outlineView(_ outlineView: NSOutlineView, tintConfigurationForItem item: Any) -> NSTintConfiguration? {
        guard let row = item as? Row, row.folder == nil, let color = row.server.chosenColor else { return nil }
        return NSTintConfiguration(fixedColor: color.color)
    }

    func outlineViewSelectionDidChange(_ notification: Notification) {
        guard !isUpdating, rows.indices.contains(outline.selectedRow - 1) else { return }
        let row = rows[outline.selectedRow - 1]
        selected = row.server.id
        selectedFolder = row.folder
        onOpen(row.server, row.folder)
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        guard let row = clickedRow else { return }
        let server = row.server
        func add(_ title: String, _ action: Selector) {
            menu.addItem(withTitle: title, action: action, keyEquivalent: "").target = self
        }
        add(String(localized: "Open"), #selector(openClicked))
        add(String(localized: "Open in New Tab"), #selector(openInNewTab))
        if app.connections[server.id]?.isEstablished == true {
            add(String(localized: "Show in Finder"), #selector(showClickedInFinder))
            if let editor = Editors.folderEditor {
                add(String(localized: "Open in \(Editors.name(of: editor))"), #selector(openClickedInEditor))
            }
        }
        if row.folder == nil, Terminals.canOpen(server) {
            add(String(localized: Terminals.actionTitle), #selector(openClickedShell))
        }
        menu.addItem(.separator())
        guard row.folder == nil else {
            add(String(localized: "Unpin from Sidebar"), #selector(unpinClicked))
            return
        }
        add(String(localized: "Edit…"), #selector(editClicked))
        if let saved = app.servers[server.id] {
            func add(_ title: String, _ items: [NSMenuItem], _ action: Selector) {
                let choices = NSMenu()
                for item in items {
                    item.target = self
                    if !item.isSeparatorItem { item.action = action }
                    choices.addItem(item)
                }
                menu.addItem(withTitle: title, action: nil, keyEquivalent: "").submenu = choices
            }
            add(String(localized: "Icon"), ServerIcon.menuItems(selected: saved.chosenIcon), #selector(chooseIcon))
            add(
                String(localized: "Icon Color"), ServerColor.menuItems(selected: saved.chosenColor),
                #selector(chooseIconColor))
        }
        if app.connections[server.id] != nil { add(String(localized: "Disconnect"), #selector(disconnectClicked)) }
        if app.servers[server.id] != nil { add(String(localized: "Remove…"), #selector(removeClicked)) }
    }
}

private final class ServerCell: NSTableCellView {
    var onDisconnect: () -> Void = {}
    private let eject = NSButton()
    private var indentation: NSLayoutConstraint?

    init(_ identifier: NSUserInterfaceItemIdentifier) {
        super.init(frame: .zero)
        self.identifier = identifier
        let icon = NSImageView()
        let label = NSTextField(labelWithString: "")
        label.lineBreakMode = .byTruncatingTail
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        eject.image = NSImage(systemSymbolName: "eject.fill", accessibilityDescription: String(localized: "Disconnect"))
        eject.isBordered = false
        eject.controlSize = .small
        eject.contentTintColor = .secondaryLabelColor
        eject.toolTip = String(localized: "Disconnect")
        eject.target = self
        eject.action = #selector(disconnect)
        // Closes the gap when there is nothing to eject.
        let row = NSStackView(views: [label, eject])
        row.spacing = 4
        // The label takes up the slack, which keeps the button at the trailing edge.
        row.distribution = .fill
        eject.setContentHuggingPriority(.required, for: .horizontal)
        for part in [icon, row] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        imageView = icon
        textField = label
        let indentation = icon.leadingAnchor.constraint(equalTo: leadingAnchor)
        self.indentation = indentation
        NSLayoutConstraint.activate([
            indentation,
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 20),
            row.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            row.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -4),
            row.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    @objc private func disconnect() { onDisconnect() }

    func show(_ row: SidebarViewController.Row, isConnected: Bool) {
        let symbol = row.folder == nil ? row.server.chosenIcon?.symbol ?? "server.rack" : "folder"
        imageView?.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        // Below the name of the server.
        indentation?.constant = row.folder == nil ? 2 : 22
        textField?.stringValue = row.folder?.displayName ?? row.server.title
        toolTip = row.folder.map {
            String(localized: "\($0.text) on \(row.server.title)", comment: "A folder on a server")
        } ?? row.server.subtitle
        eject.isHidden = !isConnected || row.folder != nil
    }
}
