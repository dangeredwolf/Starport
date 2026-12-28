import AppKit
import StarportCore

/// Sets up what to synchronize, and then shows what is going to happen, how far along it is, and how it went.
final class SyncSheetController: NSViewController {
    private static let width: CGFloat = 750
    private static let height: CGFloat = 400

    let sync: FolderSync
    var onMinimize: () -> Void = {}
    let other = NSPopUpButton()
    let mode = NSPopUpButton()
    let conflicts = NSPopUpButton()
    let excludes = NSTextField()
    let trustsSize = NSButton(
        checkboxWithTitle: String(localized: "Compare by size only"), target: nil, action: nil)
    private let path = NSTextField(labelWithString: "")
    private let explanation = NSTextField(wrappingLabelWithString: "")
    private let grid = NSStackView()
    private let conflictLabel = NSTextField(labelWithString: String(localized: "Conflicts"))
    private let up = NSButton(
        image: NSImage(systemSymbolName: "arrow.up", accessibilityDescription: String(localized: "Parent folder"))!,
        target: nil, action: nil)
    private let localChoose = NSButton(title: String(localized: "Choose…"), target: nil, action: nil)
    private let subtitle = NSTextField(labelWithString: "")
    let left = SyncListing()
    let right = SyncListing()
    private lazy var browser = Browser(app: sync.app)
    private var servers: [SavedServer] = []
    private var sourceTask: Task<Void, Never>?
    private var localTask: Task<Void, Never>?
    private var listedFolder: URL?

    /// All of the below.
    private let result = NSView()
    private let status = NSStackView()
    private let icon = NSImageView()
    private let heading = NSTextField(labelWithString: "")
    private let detail = NSTextField(wrappingLabelWithString: "")
    private let bar = NSProgressIndicator()
    let table = NSTableView()
    private let scroll = NSScrollView()

    let back = NSButton()
    let next = NSButton()
    /// While the user is asked about something.
    private var isAsking = false

    init(_ sync: FolderSync) {
        self.sync = sync
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let title = NSTextField(labelWithString: String(localized: "Synchronize"))
        title.font = .systemFont(ofSize: 15, weight: .semibold)
        subtitle.textColor = .secondaryLabelColor
        subtitle.lineBreakMode = .byTruncatingMiddle
        subtitle.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        if sync.stage == .setup { buildSetup() }
        buildStatus()
        for (button, action) in [(back, #selector(goBack)), (next, #selector(goOn))] {
            button.bezelStyle = .push
            button.target = self
            button.action = action
        }
        next.keyEquivalent = "\r"
        let buttons = NSStackView(views: [back, next])

        view = NSView()
        for part in [title, subtitle, grid, result, buttons] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            view.widthAnchor.constraint(equalToConstant: Self.width + 40),
            title.topAnchor.constraint(equalTo: view.topAnchor, constant: 20),
            title.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 20),
            subtitle.topAnchor.constraint(equalTo: title.bottomAnchor, constant: 2),
            subtitle.leadingAnchor.constraint(equalTo: title.leadingAnchor),
            subtitle.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -20),
            result.topAnchor.constraint(equalTo: subtitle.bottomAnchor, constant: 18),
            result.leadingAnchor.constraint(equalTo: title.leadingAnchor),
            result.widthAnchor.constraint(equalToConstant: Self.width),
            result.heightAnchor.constraint(equalToConstant: Self.height),
            grid.topAnchor.constraint(equalTo: result.topAnchor),
            grid.leadingAnchor.constraint(equalTo: result.leadingAnchor),
            grid.trailingAnchor.constraint(equalTo: result.trailingAnchor),
            grid.bottomAnchor.constraint(lessThanOrEqualTo: result.bottomAnchor),
            buttons.topAnchor.constraint(equalTo: result.bottomAnchor, constant: 18),
            buttons.trailingAnchor.constraint(equalTo: result.trailingAnchor),
            buttons.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -20),
        ])
        sync.onChange = { [weak self] in self?.show() }
        sync.onProgress = { [weak self] in self?.showProgress() }
        show()
        if sync.stage == .setup { Task { [sync] in await sync.suggestFolder() } }
    }

    // MARK: What to do

    private func buildSetup() {
        servers = sync.app.servers.servers
        for connection in sync.app.connections.all where !servers.contains(where: { $0.id == connection.server.id }) {
            servers.append(connection.server)
        }
        let counts = Dictionary(grouping: servers, by: \.title)
        let titles = servers.map { server in
            counts[server.title]?.count == 1 ? server.title : "\(server.title) (\(server.subtitle))"
        }
        fill(other, [String(localized: "This Mac")] + sync.others.map(\.title) + titles)
        for (index, server) in servers.enumerated() {
            let item = other.item(at: 1 + sync.others.count + index)
            item?.image = NSImage(systemSymbolName: server.kind.symbol, accessibilityDescription: nil)
            item?.toolTip = server.host
        }
        other.item(at: 0)?.image = NSImage(systemSymbolName: "desktopcomputer", accessibilityDescription: nil)
        other.target = self
        other.action = #selector(selectDestination)
        other.setAccessibilityLabel(String(localized: "Destination"))
        fill(conflicts, [String(localized: "Ask Me"), String(localized: "Keep the Newer One")])
        let source = NSTextField(labelWithString: sync.place.connection.server.title)
        source.font = .boldSystemFont(ofSize: 13)
        let sourcePath = NSTextField(labelWithString: sync.place.folder.text)
        for label in [path, sourcePath, source] {
            label.lineBreakMode = .byTruncatingMiddle
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            label.setContentHuggingPriority(.defaultLow, for: .horizontal)
            label.toolTip = label.stringValue
        }
        for label in [path, sourcePath, explanation] {
            label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
            label.textColor = .secondaryLabelColor
        }
        let serverIcon = NSImageView(image: NSImage(
            systemSymbolName: sync.place.connection.server.kind.symbol, accessibilityDescription: nil)!)
        let sourceTitle = NSStackView(views: [serverIcon, source])
        localChoose.target = self
        localChoose.action = #selector(chooseFolder)
        localChoose.controlSize = .small
        up.target = self
        up.action = #selector(goUp)
        up.controlSize = .small
        let destinationPath = NSStackView(views: [path, localChoose, up])
        destinationPath.detachesHiddenViews = true
        left.table.setAccessibilityLabel(sync.place.title)
        right.table.setAccessibilityLabel(String(localized: "Destination files"))
        right.open = { [weak self] name in
            guard let self, let folder = browser.folder else { return }
            browser.open(folder.child(name: name))
        }
        browser.onContents = { [weak self] items, _ in
            let rows = await SyncListing.remote(items)
            guard !Task.isCancelled, let self, other.indexOfSelectedItem > 0 else { return }
            right.display(rows)
        }
        browser.onChange = { [weak self] in self?.remoteChanged() }
        left.display(message: String(localized: "Loading…"))
        sourceTask = Task { [weak self, place = sync.place] in
            do {
                let items = try await place.connection.contents(of: place.folder)
                let rows = await SyncListing.remote(items)
                if !Task.isCancelled { self?.left.display(rows) }
            } catch { self?.left.display(message: error.localizedDescription) }
        }

        excludes.placeholderString = "*.log, cache/"
        excludes.delegate = self
        excludes.setAccessibilityLabel(String(localized: "Leave out"))
        for popup in [other, mode, conflicts] {
            popup.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        for control in [mode, conflicts, trustsSize] as [NSControl] {
            control.target = self
            control.action = #selector(optionsChanged)
        }
        trustsSize.toolTip = String(localized: "Files of the same size are treated as identical.")
        let options = NSStackView(views: [
            NSTextField(labelWithString: String(localized: "Sync")), mode, conflictLabel, conflicts,
        ])
        let filters = NSStackView(views: [
            NSTextField(labelWithString: String(localized: "Leave out")), excludes, trustsSize,
        ])
        explanation.preferredMaxLayoutWidth = Self.width
        let panes = NSGridView(views: [[sourceTitle, other], [sourcePath, destinationPath], [left.scroll, right.scroll]])
        panes.columnSpacing = 14
        panes.rowSpacing = 5
        panes.xPlacement = .fill
        panes.yPlacement = .center
        panes.row(at: 2).yPlacement = .fill
        grid.orientation = .vertical
        grid.alignment = .leading
        grid.spacing = 8
        for part in [panes, options, explanation, filters] {
            grid.addArrangedSubview(part)
            part.widthAnchor.constraint(equalToConstant: Self.width).isActive = true
        }
        NSLayoutConstraint.activate([
            left.scroll.widthAnchor.constraint(equalTo: right.scroll.widthAnchor),
            panes.heightAnchor.constraint(equalToConstant: 290),
            mode.widthAnchor.constraint(equalToConstant: 300),
            explanation.heightAnchor.constraint(equalToConstant: 32),
        ])
    }

    @objc func selectDestination() {
        localTask?.cancel()
        listedFolder = nil
        let index = other.indexOfSelectedItem - 1
        browser.stop()
        if index < 0 {
            sync.destination = .mac
            show()
        } else if index < sync.others.count {
            let place = sync.others[index]
            browser.open(place.connection.server, folder: place.folder)
        } else {
            browser.open(servers[index - sync.others.count])
        }
    }

    @objc private func goUp() { browser.goUp() }

    private func remoteChanged() {
        guard other.indexOfSelectedItem > 0, sync.stage == .setup else { return }
        sync.destination = .server(nil)
        switch browser.state {
        case .empty: right.display(message: String(localized: "Disconnected"))
        case .failed(let error): right.display(message: error.localizedDescription)
        case .loading: right.display(message: String(localized: "Loading…"))
        case .ready:
            if let connection = browser.connection, let folder = browser.folder {
                sync.destination = .server(SyncPlace(connection: connection, folder: folder))
            }
        }
        show()
    }

    private func listLocal() {
        guard let folder = sync.folder else {
            right.display(message: String(localized: "Choose a folder or select a server above."))
            return
        }
        guard folder != listedFolder else { return }
        listedFolder = folder
        localTask?.cancel()
        right.display(message: String(localized: "Loading…"))
        localTask = Task { [weak self] in
            do {
                let rows = try await SyncListing.local(folder)
                if !Task.isCancelled { self?.right.display(rows) }
            } catch {
                if !Task.isCancelled { self?.right.display(message: error.localizedDescription) }
            }
        }
    }

    override func viewDidDisappear() {
        super.viewDidDisappear()
        sourceTask?.cancel()
        localTask?.cancel()
        browser.stop()
    }

    /// Several servers may go by the same name, which a pop-up button would only take once.
    private func fill(_ popup: NSPopUpButton, _ titles: [String]) {
        let selected = popup.indexOfSelectedItem
        popup.removeAllItems()
        for title in titles { popup.menu?.addItem(withTitle: title, action: nil, keyEquivalent: "") }
        popup.selectItem(at: titles.indices.contains(selected) ? selected : 0)
    }

    @objc func optionsChanged() {
        sync.mode = FolderSync.modes[max(mode.indexOfSelectedItem, 0)]
        sync.keepsNewer = conflicts.indexOfSelectedItem == 1
        sync.excludes = excludes.stringValue
        sync.trustsSize = trustsSize.state == .on
        show()
    }

    private func showSetup() {
        let local = other.indexOfSelectedItem == 0
        localChoose.isHidden = !local
        up.isHidden = local
        up.isEnabled = browser.canGoUp
        if local {
            path.stringValue = sync.folder?.path ?? String(localized: "No folder selected")
            listLocal()
        } else {
            path.stringValue = browser.folder?.text ?? browser.location?.server.host ?? ""
        }
        path.toolTip = path.stringValue
        fill(mode, FolderSync.modes.map(sync.title(of:)))
        let waiting = !local && sync.otherPlace == nil
        mode.isEnabled = !waiting
        explanation.stringValue = waiting ? "" : (sync.destinationWarning ?? sync.explanation)
        explanation.textColor = sync.destinationWarning == nil ? .secondaryLabelColor : .systemOrange
        conflictLabel.isHidden = !sync.canConflict
        conflicts.isHidden = !sync.canConflict
    }

    @objc private func chooseFolder() {
        guard let window = view.window else { return }
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.canCreateDirectories = true
        panel.directoryURL = sync.folder
        panel.prompt = String(localized: "Choose")
        panel.beginSheetModal(for: window) { [weak self] response in
            guard let self, response == .OK, let folder = panel.url else { return }
            #if MAC_APP_STORE
            // It is suggested again the next time.
            SandboxAccess.current?.remember([folder], for: SandboxAccess.sync(folder))
            #endif
            sync.folder = folder
            show()
        }
    }

    // MARK: What comes of it

    private func buildStatus() {
        heading.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        heading.lineBreakMode = .byTruncatingTail
        heading.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        detail.textColor = .secondaryLabelColor
        detail.isSelectable = true
        detail.preferredMaxLayoutWidth = Self.width - 40
        icon.symbolConfiguration = .init(pointSize: 26, weight: .regular)
        icon.setAccessibilityElement(false)
        let texts = NSStackView(views: [heading, detail])
        texts.orientation = .vertical
        texts.alignment = .leading
        texts.spacing = 4
        let top = NSStackView(views: [icon, texts])
        top.spacing = 12

        bar.style = .bar
        bar.maxValue = 1
        table.addTableColumn(NSTableColumn(identifier: .init("change")))
        table.headerView = nil
        table.rowHeight = 40
        table.selectionHighlightStyle = .none
        table.dataSource = self
        table.delegate = self
        table.setAccessibilityLabel(String(localized: "Changes"))
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder

        status.setViews([top, bar], in: .top)
        status.orientation = .vertical
        status.alignment = .leading
        status.spacing = 12
        for part in [status, scroll] {
            part.translatesAutoresizingMaskIntoConstraints = false
            result.addSubview(part)
            part.leadingAnchor.constraint(equalTo: result.leadingAnchor).isActive = true
            part.trailingAnchor.constraint(equalTo: result.trailingAnchor).isActive = true
        }
        NSLayoutConstraint.activate([
            bar.widthAnchor.constraint(equalToConstant: Self.width),
            status.topAnchor.constraint(equalTo: result.topAnchor),
            scroll.topAnchor.constraint(equalTo: status.bottomAnchor, constant: 12),
            scroll.bottomAnchor.constraint(equalTo: result.bottomAnchor),
        ])
    }

    private func show() {
        let stage = sync.stage
        let isBusy = stage == .comparing || stage == .working
        grid.isHidden = stage != .setup
        result.isHidden = stage == .setup
        if stage == .setup {
            subtitle.stringValue = String(localized: "Compare folders, then review changes before synchronizing.")
            showSetup()
        } else {
            let destination = sync.otherPlace?.title ?? sync.folder?.path ?? ""
            subtitle.stringValue = "\(sync.place.title)  ↔  \(destination)"
        }
        subtitle.toolTip = subtitle.stringValue

        heading.stringValue = sync.title
        let symbol: (name: String, color: NSColor) = switch sync.outcome {
        case .success: ("checkmark.circle", NSColor.systemGreen)
        case .incomplete: ("exclamationmark.triangle", NSColor.systemOrange)
        case .stopped: ("stop.circle", NSColor.secondaryLabelColor)
        case .failure: ("xmark.octagon", NSColor.systemRed)
        }
        icon.isHidden = stage != .done
        icon.image = NSImage(systemSymbolName: symbol.name, accessibilityDescription: nil)
        icon.contentTintColor = symbol.color
        bar.isHidden = !isBusy
        if isBusy { bar.startAnimation(nil) } else { bar.stopAnimation(nil) }
        showProgress()
        scroll.isHidden = stage != .review && (stage != .done || sync.lineCount == 0)
        showLines()

        let titles: (back: String, next: String) = switch stage {
        case .setup: (String(localized: "Cancel"), String(localized: "Compare"))
        case .comparing: (String(localized: "Cancel"), "")
        case .review: (String(localized: "Back"), String(localized: "Synchronize"))
        case .working: (String(localized: "Stop"), String(localized: "Minimize to Transfers"))
        case .done: ("", String(localized: "Done"))
        }
        back.title = titles.back
        back.isHidden = titles.back.isEmpty
        back.isEnabled = true
        // It would stop without a question.
        back.keyEquivalent = stage == .working ? "" : "\u{1b}"
        next.title = titles.next
        next.isHidden = titles.next.isEmpty
        next.isEnabled = stage != .setup || sync.canCompare
    }

    private func showProgress() {
        detail.stringValue = sync.detail
        detail.isHidden = sync.detail.isEmpty
        bar.isIndeterminate = sync.fraction == nil
        bar.doubleValue = sync.fraction ?? 0
    }

    /// Keeps the views that are there, and with them what has the keyboard.
    private func showLines() {
        guard sync.stage == .review || sync.stage == .done else { return }
        guard table.numberOfRows == sync.lineCount, sync.stage == .review else { return table.reloadData() }
        table.enumerateAvailableRowViews { [sync] row, index in
            (row.view(atColumn: 0) as? SyncLineView)?.show(sync.line(index), choices: sync.keepTitles)
        }
    }

    @objc private func goBack() {
        switch sync.stage {
        case .setup, .done: dismiss(nil)
        case .comparing, .review: sync.goBack()
        case .working:
            back.isEnabled = false
            sync.stop()
        }
    }

    @objc private func goOn() {
        switch sync.stage {
        case .setup:
            // The text may still be in the middle of being edited.
            optionsChanged()
            sync.compare()
        case .review: synchronize()
        case .done: dismiss(nil)
        case .working:
            onMinimize()
            dismiss(nil)
        case .comparing: break
        }
    }

    private func synchronize() {
        guard let window = view.window, !isAsking else { return }
        guard let side = sync.drasticSide else { return sync.synchronize() }
        isAsking = true
        let alert = NSAlert()
        alert.alertStyle = .critical
        alert.messageText = String(localized: "Delete most files on \(side)?")
        alert.informativeText = String(localized: """
            This deletes all files in this folder, or most of them. Is the folder on the other side the right one, \
            and is everything there that should be?
            """)
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.addButton(withTitle: String(localized: "Delete")).hasDestructiveAction = true
        alert.beginSheetModal(for: window) { [weak self] response in
            self?.isAsking = false
            if response == .alertSecondButtonReturn { self?.sync.synchronize() }
        }
    }
}

extension SyncSheetController: NSTextFieldDelegate {
    func controlTextDidChange(_ notification: Notification) { sync.excludes = excludes.stringValue }
}

extension SyncSheetController: NSTableViewDataSource, NSTableViewDelegate {
    func numberOfRows(in tableView: NSTableView) -> Int {
        sync.stage == .review || sync.stage == .done ? sync.lineCount : 0
    }

    func tableView(_ tableView: NSTableView, viewFor column: NSTableColumn?, row: Int) -> NSView? {
        let id = NSUserInterfaceItemIdentifier("line")
        let view = tableView.makeView(withIdentifier: id, owner: nil) as? SyncLineView ?? SyncLineView()
        view.identifier = id
        view.onToggle = { [weak self] view, isOn in
            guard let self else { return }
            sync.set(table.row(for: view), isOn: isOn)
        }
        view.onKeep = { [weak self] view, end in
            guard let self else { return }
            sync.keep(end, at: table.row(for: view))
        }
        view.show(sync.line(row), choices: sync.keepTitles)
        return view
    }
}

/// Something that is going to happen, to be left out or decided about.
final class SyncLineView: NSTableCellView {
    let box = NSButton(checkboxWithTitle: "", target: nil, action: nil)
    let keep = NSPopUpButton()
    private let name = NSTextField(labelWithString: "")
    private let detail = NSTextField(labelWithString: "")
    var onToggle: (SyncLineView, Bool) -> Void = { _, _ in }
    var onKeep: (SyncLineView, SyncEnd?) -> Void = { _, _ in }

    init() {
        super.init(frame: .zero)
        // The end of a path says more than what it begins with.
        name.lineBreakMode = .byTruncatingMiddle
        detail.lineBreakMode = .byTruncatingTail
        detail.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        let texts = NSStackView(views: [name, detail])
        texts.orientation = .vertical
        texts.alignment = .leading
        texts.spacing = 1
        for label in [name, detail] {
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        texts.setHuggingPriority(.init(1), for: .horizontal)
        keep.controlSize = .small
        keep.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        box.target = self
        box.action = #selector(toggled)
        keep.target = self
        keep.action = #selector(chosen)
        let content = NSStackView(views: [box, texts, keep])
        content.edgeInsets = NSEdgeInsets(top: 0, left: 4, bottom: 0, right: 4)
        content.translatesAutoresizingMaskIntoConstraints = false
        addSubview(content)
        NSLayoutConstraint.activate([
            content.leadingAnchor.constraint(equalTo: leadingAnchor),
            content.trailingAnchor.constraint(equalTo: trailingAnchor),
            content.centerYAnchor.constraint(equalTo: centerYAnchor),
            keep.widthAnchor.constraint(lessThanOrEqualToConstant: 200),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func show(_ line: FolderSync.Line, choices: [String]) {
        name.stringValue = line.name
        detail.stringValue = line.detail
        detail.textColor = line.isRemoval ? .systemRed : .secondaryLabelColor
        toolTip = "\(line.name)\n\(line.detail)"
        box.isHidden = line.isOn == nil
        box.state = line.isOn == true ? .on : .off
        box.setAccessibilityLabel(line.name)
        keep.isHidden = !line.isConflict
        keep.setAccessibilityLabel(line.name)
        if line.isConflict {
            if keep.itemTitles != choices {
                keep.removeAllItems()
                for choice in choices { keep.menu?.addItem(withTitle: choice, action: nil, keyEquivalent: "") }
            }
            let index = switch line.kept {
            case nil: 0
            case .first: 1
            case .second: 2
            }
            keep.selectItem(at: index)
        }
    }

    @objc private func toggled() { onToggle(self, box.state == .on) }

    @objc private func chosen() {
        let ends: [SyncEnd?] = [nil, .first, .second]
        onKeep(self, ends[max(keep.indexOfSelectedItem, 0)])
    }
}

/// A single directory listing. Only the destination can be changed.
final class SyncListing: NSObject, NSTableViewDataSource, NSTableViewDelegate {
    nonisolated struct Row: Sendable {
        let name: String
        let size: UInt64?
        let folder: Bool
        var child: Data?
    }

    let scroll = NSScrollView()
    let table = NSTableView()
    private let message = NSTextField(wrappingLabelWithString: "")
    private(set) var rows: [Row] = []
    var open: (Data) -> Void = { _ in }

    override init() {
        super.init()
        let name = NSTableColumn(identifier: .init("name"))
        name.title = String(localized: "Name")
        name.width = 260
        let size = NSTableColumn(identifier: .init("size"))
        size.title = String(localized: "Size")
        size.headerCell.alignment = .right
        size.width = 82
        size.resizingMask = []
        table.addTableColumn(name)
        table.addTableColumn(size)
        table.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        table.rowHeight = 22
        table.usesAlternatingRowBackgroundColors = true
        table.delegate = self
        table.dataSource = self
        table.target = self
        table.doubleAction = #selector(doubleClick)
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.documentView = table
        message.textColor = .secondaryLabelColor
        message.alignment = .center
        message.translatesAutoresizingMaskIntoConstraints = false
        scroll.addSubview(message)
        NSLayoutConstraint.activate([
            message.widthAnchor.constraint(equalTo: scroll.widthAnchor, constant: -32),
            message.centerXAnchor.constraint(equalTo: scroll.centerXAnchor),
            message.centerYAnchor.constraint(equalTo: scroll.centerYAnchor),
        ])
    }

    func display(_ rows: [Row] = [], message text: String = String(localized: "Empty folder")) {
        self.rows = rows
        message.stringValue = text
        message.isHidden = !rows.isEmpty
        table.deselectAll(nil)
        table.reloadData()
        table.scroll(.zero)
    }

    @concurrent
    nonisolated static func local(_ url: URL) async throws -> [Row] {
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .fileSizeKey]
        let files = try FileManager.default.contentsOfDirectory(at: url, includingPropertiesForKeys: Array(keys))
        return try files.map { file in
            try Task.checkCancellation()
            let info = try file.resourceValues(forKeys: keys)
            return Row(name: file.lastPathComponent, size: info.fileSize.map(UInt64.init), folder: info.isDirectory == true)
        }.sorted {
            if $0.folder != $1.folder { return $0.folder }
            return $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
    }

    nonisolated static func remote(_ items: [FileItem]) async -> [Row] {
        await FileOrder().sort(items).map {
            Row(name: $0.name, size: $0.size, folder: $0.isFolder, child: $0.isFolder ? $0.rawName : nil)
        }
    }

    @objc private func doubleClick() {
        let index = table.clickedRow
        if rows.indices.contains(index), let child = rows[index].child { open(child) }
    }

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, viewFor column: NSTableColumn?, row: Int) -> NSView? {
        guard let id = column?.identifier else { return nil }
        let item = rows[row]
        let cell: NSTableCellView
        if let reused = table.makeView(withIdentifier: id, owner: nil) as? NSTableCellView {
            cell = reused
        } else {
            cell = NSTableCellView()
            cell.identifier = id
            let label = NSTextField(labelWithString: "")
            label.lineBreakMode = .byTruncatingMiddle
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            let stack = NSStackView()
            if id.rawValue == "name" {
                let icon = NSImageView()
                icon.widthAnchor.constraint(equalToConstant: 16).isActive = true
                stack.addView(icon, in: .leading)
                cell.imageView = icon
            } else {
                label.textColor = .secondaryLabelColor
                label.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
                label.alignment = .right
            }
            stack.addView(label, in: id.rawValue == "size" ? .trailing : .leading)
            cell.textField = label
            stack.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(stack)
            NSLayoutConstraint.activate([
                stack.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 3),
                stack.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -3),
                stack.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            ])
        }
        if let icon = cell.imageView {
            icon.image = NSImage(systemSymbolName: item.folder ? "folder.fill" : "doc", accessibilityDescription: nil)
            icon.contentTintColor = item.folder ? .systemBlue : .secondaryLabelColor
            cell.textField?.stringValue = item.name
            cell.toolTip = item.name
        } else {
            cell.textField?.stringValue = item.folder ? "–" : item.size.map(Words.bytes) ?? "–"
        }
        return cell
    }
}
