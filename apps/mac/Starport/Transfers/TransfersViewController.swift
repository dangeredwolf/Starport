import AppKit
import StarportCore

/// The list behind the toolbar button: transfers, files that were edited in other apps, and what was put on
/// servers in Finder.
final class TransfersViewController: NSViewController, NSTableViewDataSource, NSTableViewDelegate, NSMenuDelegate {
    private enum Row {
        case sync(FolderSync)
        case drive(DriveStatus)
        case edit(Edit)
        case transfer(Transfer)

        /// Whether it is the same as before, as far as that can be told.
        func isSame(as other: Row) -> Bool {
            switch (self, other) {
            case (.sync(let sync), .sync(let other)): sync === other
            case (.transfer(let transfer), .transfer(let other)): transfer === other
            case (.edit(let edit), .edit(let other)): edit === other
            case (.drive(let status), .drive(let other)): status.drive === other.drive
            default: false
            }
        }
    }

    private let app: AppContext
    private let restore: (FolderSync) -> Void
    private let center: TransferCenter
    private let edits: EditCenter
    private let drives: DriveCenter
    private let table = ActivityTable()
    private let empty = NSTextField(labelWithString: String(localized: "No Transfers"))
    private let clearButton = NSButton()
    private let pauseButton = NSButton()
    private var shown: [Row] = []
    /// What there is to say about the transfers that the user wants to know more about.
    private var details: [ObjectIdentifier: ActivityDetails] = [:]
    private var isLoading: Set<ObjectIdentifier> = []
    private var observers = Observers()

    init(app: AppContext, restore: @escaping (FolderSync) -> Void) {
        self.app = app
        self.restore = restore
        center = app.transfers
        edits = app.edits
        drives = app.drives
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let title = NSTextField(labelWithString: String(localized: "Transfers"))
        title.font = .boldSystemFont(ofSize: NSFont.systemFontSize)
        clearButton.title = String(localized: "Clear")
        clearButton.action = #selector(clear)
        pauseButton.action = #selector(pauseOrResumeAll)
        for button in [clearButton, pauseButton] {
            button.bezelStyle = .accessoryBarAction
            button.target = self
        }

        table.addTableColumn(NSTableColumn(identifier: .init("transfer")))
        table.headerView = nil
        table.style = .fullWidth
        table.rowHeight = ActivityRow.height
        table.target = self
        table.doubleAction = #selector(toggleClicked)
        table.onKey = { [weak self] in self?.pressed($0) ?? false }
        let menu = NSMenu()
        menu.delegate = self
        table.menu = menu
        table.backgroundColor = .clear
        table.gridStyleMask = .solidHorizontalGridLineMask
        table.dataSource = self
        table.delegate = self
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.drawsBackground = false
        empty.textColor = .secondaryLabelColor

        let view = NSView()
        for part in [title, pauseButton, clearButton, scroll, empty] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            view.widthAnchor.constraint(equalToConstant: 380),
            title.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 14),
            title.topAnchor.constraint(equalTo: view.topAnchor, constant: 12),
            clearButton.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -10),
            clearButton.centerYAnchor.constraint(equalTo: title.centerYAnchor),
            pauseButton.trailingAnchor.constraint(equalTo: clearButton.leadingAnchor, constant: -4),
            pauseButton.centerYAnchor.constraint(equalTo: title.centerYAnchor),
            scroll.topAnchor.constraint(equalTo: title.bottomAnchor, constant: 10),
            scroll.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scroll.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            empty.centerXAnchor.constraint(equalTo: scroll.centerXAnchor),
            empty.centerYAnchor.constraint(equalTo: scroll.centerYAnchor, constant: -8),
        ])
        self.view = view
        observers.observe(AppContext.syncsChanged, from: app) { [weak self] _ in self?.reload() }
        observers.observe(TransferCenter.didChange, from: center) { [weak self] _ in self?.reload() }
        observers.observe(EditCenter.didChange, from: edits) { [weak self] _ in self?.reload() }
        observers.observe(DriveCenter.didChange, from: drives) { [weak self] _ in self?.reload() }
        observers.observe(DriveCenter.didProgress, from: drives) { [weak self] _ in self?.refresh() }
        observers.observe(TransferCenter.didProgress, from: center) { [weak self] _ in self?.refresh() }
        observers.observe(EditCenter.didProgress, from: edits) { [weak self] _ in self?.refresh() }
        reload()
    }

    private func reload() {
        let before = shown
        shown = app.backgroundSyncs.map(Row.sync) + drives.statuses.map(Row.drive)
        shown += edits.noteworthy.map(Row.edit) + center.transfers.map(Row.transfer)
        let known = Set(center.transfers.map(ObjectIdentifier.init))
        details = details.filter { known.contains($0.key) }
        if before.count == shown.count, zip(before, shown).allSatisfy({ $0.isSame(as: $1) }) {
            // This happens rather often. What the user has selected or is about to click on stays as it is.
            refresh()
        } else {
            let selected = before.indices.contains(table.selectedRow) ? before[table.selectedRow] : nil
            table.reloadData()
            if let selected, let row = shown.firstIndex(where: { $0.isSame(as: selected) }) {
                table.selectRowIndexes([row], byExtendingSelection: false)
            }
        }
        pauseButton.isHidden = !center.canPauseAny && !center.canResumeAny
        pauseButton.title = center.canPauseAny ? String(localized: "Pause All") : String(localized: "Resume All")
        empty.isHidden = !shown.isEmpty
        clearButton.isEnabled = shown.contains { row in
            switch row {
            case .sync(let sync): sync.stage == .done
            case .drive(let status): status.isFinished
            case .edit(let edit): edit.job == nil && !edit.needsAttention
            case .transfer(let transfer): transfer.isClearable
            }
        }
        updateSize()
    }

    private func updateSize() {
        let most = 6 * (table.rowHeight + 1)
        let rows = shown.indices.reduce(0) { $0 + height(of: $1) + 1 }
        preferredContentSize = NSSize(width: 380, height: 40 + max(2 * (table.rowHeight + 1), min(rows, most)))
    }

    private func refresh() {
        for row in shown.indices {
            let view = table.view(atColumn: 0, row: row, makeIfNecessary: false)
            if let view = view as? ActivityRow { fill(view, row) }
            if let transfer = transfer(at: row), details[ObjectIdentifier(transfer)] != nil { loadDetails(of: transfer) }
        }
    }

    private func fill(_ view: ActivityRow, _ row: Int) {
        guard let transfer = transfer(at: row) else { return view.show(activity(at: row)) }
        let shown = details[ObjectIdentifier(transfer)]
        let more = Activity.Action(
            symbol: shown == nil ? "chevron.down.circle" : "chevron.up.circle", label: Self.moreLabel(isOpen: shown != nil)
        ) { [weak self] in self?.toggle(transfer) }
        view.show(activity(at: row), details: shown, more: more)
    }

    private static func moreLabel(isOpen: Bool) -> String {
        isOpen ? String(localized: "Hide Details") : String(localized: "Show Details")
    }

    private func transfer(at row: Int) -> Transfer? {
        guard shown.indices.contains(row), case .transfer(let transfer) = shown[row] else { return nil }
        return transfer
    }

    // MARK: Details

    private func height(of row: Int) -> CGFloat {
        let details = transfer(at: row).flatMap { details[ObjectIdentifier($0)] }
        return ActivityRow.height + (details?.height ?? 0)
    }

    func tableView(_ tableView: NSTableView, heightOfRow row: Int) -> CGFloat { height(of: row) }

    private func toggle(_ transfer: Transfer) {
        let id = ObjectIdentifier(transfer)
        if details.removeValue(forKey: id) == nil {
            details[id] = ActivityDetails(transfer)
            loadDetails(of: transfer)
        }
        resized(transfer)
    }

    private func resized(_ transfer: Transfer) {
        guard let row = shown.firstIndex(where: { $0.isSame(as: .transfer(transfer)) }) else { return }
        table.noteHeightOfRows(withIndexesChanged: [row])
        if let view = table.view(atColumn: 0, row: row, makeIfNecessary: false) as? ActivityRow { fill(view, row) }
        updateSize()
    }

    /// Asks for what is in it on the side, as there can be a lot.
    private func loadDetails(of transfer: Transfer) {
        let id = ObjectIdentifier(transfer)
        guard isLoading.insert(id).inserted else { return }
        Task { [weak self] in
            let contents = await TransferParts(transfer, most: 20)
            guard let self else { return }
            isLoading.remove(id)
            guard let old = details[id] else { return }
            let new = ActivityDetails(transfer, contents)
            details[id] = new
            if new.lines.count != old.lines.count {
                resized(transfer)
            } else if let row = shown.firstIndex(where: { $0.isSame(as: .transfer(transfer)) }),
                let view = table.view(atColumn: 0, row: row, makeIfNecessary: false) as? ActivityRow
            {
                fill(view, row)
            }
        }
    }

    // MARK: Menu and keys

    @objc private func toggleClicked() {
        open(table.clickedRow)
    }

    private func open(_ row: Int) {
        guard shown.indices.contains(row) else { return }
        if case .sync(let sync) = shown[row] { restore(sync) }
        else { transfer(at: row).map(toggle) }
    }

    /// Return opens the details, Space pauses, and Delete takes what is over off the list.
    private func pressed(_ key: String) -> Bool {
        if key == "\r", shown.indices.contains(table.selectedRow), case .sync = shown[table.selectedRow] {
            open(table.selectedRow)
            return true
        }
        guard let transfer = transfer(at: table.selectedRow) else { return false }
        switch key {
        case "\r": toggle(transfer)
        case " ":
            if transfer.canResume { center.retry(transfer) } else if transfer.canPause { transfer.pause() }
        case "\u{7f}":
            if transfer.isOver { center.remove(transfer) }
        default: return false
        }
        return true
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let row = table.clickedRow >= 0 ? table.clickedRow : table.selectedRow
        guard shown.indices.contains(row) else { return }
        var groups = activity(at: row).menu
        if let transfer = transfer(at: row) {
            let isOpen = details[ObjectIdentifier(transfer)] != nil
            let more = Activity.Action(symbol: "", label: Self.moreLabel(isOpen: isOpen)) { [weak self] in
                self?.toggle(transfer)
            }
            groups.insert([more], at: 0)
        } else {
            guard case .sync = shown[row] else { return }
        }
        for group in groups where !group.isEmpty {
            if !menu.items.isEmpty { menu.addItem(.separator()) }
            for action in group {
                let item = menu.addItem(withTitle: action.label, action: #selector(runItem), keyEquivalent: "")
                item.target = self
                item.representedObject = action
            }
        }
    }

    @objc private func runItem(_ item: NSMenuItem) {
        (item.representedObject as? Activity.Action)?.run()
    }

    @objc private func pauseOrResumeAll() {
        if center.canPauseAny { center.pauseAll() } else { center.resumeAll() }
    }

    private func activity(at row: Int) -> Activity {
        switch shown[row] {
        case .sync(let sync): Activity(sync) { [weak self] in self?.restore(sync) }
        case .drive(let status): Activity(DriveStatus(status.drive, status.subject))
        case .edit(let edit): Activity(edit)
        case .transfer(let transfer): Activity(transfer, in: center)
        }
    }

    @objc private func clear() {
        app.backgroundSyncs.removeAll { $0.stage == .done }
        center.clearFinished()
        edits.clearFinished()
        drives.clearFinished()
    }

    func numberOfRows(in tableView: NSTableView) -> Int { shown.count }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
        let view = ActivityRowView()
        view.isLast = row == shown.count - 1
        return view
    }

    func tableView(_ tableView: NSTableView, viewFor column: NSTableColumn?, row: Int) -> NSView? {
        let id = NSUserInterfaceItemIdentifier("row")
        let view = tableView.makeView(withIdentifier: id, owner: nil) as? ActivityRow ?? ActivityRow()
        view.identifier = id
        fill(view, row)
        return view
    }
}

/// Has lines between rows, but none after the last one or where there are no rows.
private final class ActivityTable: NSTableView {
    /// Returns whether the key means something.
    var onKey: (String) -> Bool = { _ in false }

    override func keyDown(with event: NSEvent) {
        if !onKey(event.charactersIgnoringModifiers ?? "") { super.keyDown(with: event) }
    }

    override func drawGrid(inClipRect clipRect: NSRect) {}
}

private final class ActivityRowView: NSTableRowView {
    var isLast = false

    /// As the text would have to be white otherwise.
    override var isEmphasized: Bool {
        get { false }
        set {}
    }

    override func drawSeparator(in dirtyRect: NSRect) {
        if !isLast { super.drawSeparator(in: dirtyRect) }
    }
}
