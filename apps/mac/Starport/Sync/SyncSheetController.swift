import AppKit
import StarportCore

/// Sets up what to synchronize, and then shows what is going to happen, how far along it is, and how it went.
final class SyncSheetController: NSViewController {
    private static let width: CGFloat = 500
    private static let height: CGFloat = 400

    let sync: FolderSync
    let other = NSPopUpButton()
    let mode = NSPopUpButton()
    let conflicts = NSPopUpButton()
    let excludes = NSTextField()
    let trustsSize = NSButton(
        checkboxWithTitle: String(localized: "Compare by size only"), target: nil, action: nil)
    private let path = NSTextField(labelWithString: "")
    private let explanation = NSTextField(wrappingLabelWithString: "")
    private var grid = NSGridView()
    private var folderRow: NSGridRow?
    private var conflictRow: NSGridRow?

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
        let subtitle = NSTextField(labelWithString: sync.place.title)
        subtitle.textColor = .secondaryLabelColor
        subtitle.lineBreakMode = .byTruncatingMiddle
        subtitle.toolTip = sync.place.title

        buildSetup()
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
        Task { [sync] in await sync.suggestFolder() }
    }

    // MARK: What to do

    private func buildSetup() {
        fill(other, [String(localized: "This Mac")] + sync.others.map(\.title))
        fill(conflicts, [String(localized: "Ask Me"), String(localized: "Keep the Newer One")])
        path.lineBreakMode = .byTruncatingMiddle
        path.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        path.setContentHuggingPriority(.defaultLow, for: .horizontal)
        let choose = NSButton(title: String(localized: "Choose…"), target: self, action: #selector(chooseFolder))
        let folder = NSStackView(views: [path, choose])
        excludes.placeholderString = "*.log, cache/"
        excludes.delegate = self
        for popup in [other, mode, conflicts] {
            popup.target = self
            popup.action = #selector(optionsChanged)
            popup.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        trustsSize.target = self
        trustsSize.action = #selector(optionsChanged)

        func note(_ label: NSTextField) -> NSTextField {
            label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
            label.textColor = .secondaryLabelColor
            label.preferredMaxLayoutWidth = 340
            return label
        }
        func label(_ text: String) -> NSTextField { NSTextField(labelWithString: text) }
        let empty = NSGridCell.emptyContentView
        grid = NSGridView(views: [
            [label(String(localized: "With:")), other],
            [label(String(localized: "Folder:")), folder],
            [label(String(localized: "What to do:")), mode],
            [empty, note(explanation)],
            [label(String(localized: "If both were changed:")), conflicts],
            [label(String(localized: "Leave out:")), excludes],
            [empty, trustsSize],
            [empty, note(NSTextField(wrappingLabelWithString: String(localized: """
                Faster the first time, but does not notice files that differ and are of the same size.
                """)))],
            [empty, note(NSTextField(wrappingLabelWithString: String(localized: """
                You will see what is going to happen before anything does.
                """)))],
        ])
        folderRow = grid.cell(for: folder)?.row
        conflictRow = grid.cell(for: conflicts)?.row
        grid.rowSpacing = 10
        grid.columnSpacing = 8
        grid.rowAlignment = .firstBaseline
        grid.column(at: 0).xPlacement = .trailing
        grid.column(at: 1).xPlacement = .fill
    }

    /// Several servers may go by the same name, which a pop-up button would only take once.
    private func fill(_ popup: NSPopUpButton, _ titles: [String]) {
        let selected = popup.indexOfSelectedItem
        popup.removeAllItems()
        for title in titles { popup.menu?.addItem(withTitle: title, action: nil, keyEquivalent: "") }
        popup.selectItem(at: titles.indices.contains(selected) ? selected : 0)
    }

    @objc func optionsChanged() {
        let place = other.indexOfSelectedItem
        sync.other = place > 0 ? place - 1 : nil
        sync.mode = FolderSync.modes[max(mode.indexOfSelectedItem, 0)]
        sync.keepsNewer = conflicts.indexOfSelectedItem == 1
        sync.excludes = excludes.stringValue
        sync.trustsSize = trustsSize.state == .on
        show()
    }

    private func showSetup() {
        folderRow?.isHidden = sync.other != nil
        path.stringValue = sync.folder?.path ?? String(localized: "Not chosen yet")
        path.toolTip = sync.folder?.path
        path.textColor = sync.folder == nil ? .secondaryLabelColor : .labelColor
        fill(mode, FolderSync.modes.map(sync.title(of:)))
        explanation.stringValue = sync.explanation
        conflictRow?.isHidden = !sync.canConflict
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
        if stage == .setup { showSetup() }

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
        case .working: (String(localized: "Stop"), "")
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
        case .comparing, .working: break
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
