import AppKit
import StarportCore

/// Lets the user choose which servers to take over from other apps, such as Cyberduck or Transmit.
final class ImportSheetController: NSViewController {
    private static let width: CGFloat = 420

    private let servers: ServerList
    private(set) var rows: [(bookmark: Bookmark, isChosen: Bool)] = []
    let table = NSTableView()
    let all = NSButton(checkboxWithTitle: String(localized: "Select All"), target: nil, action: nil)
    let done = NSButton()
    private let choose = NSButton()
    private let spinner = NSProgressIndicator()
    private let note = NSTextField(wrappingLabelWithString: "")
    private var loading: Task<Void, Never>?
    /// To begin with, or `nil` for the bookmarks of the apps on this Mac.
    private let files: [URL]?
    /// macOS keeps the data of other apps from us, but choosing it in a panel allows it.
    private var blocked: URL?

    init(servers: ServerList, files: [URL]? = nil) {
        self.servers = servers
        self.files = files
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let heading = NSTextField(labelWithString: String(localized: "Import Bookmarks"))
        heading.font = .systemFont(ofSize: 15, weight: .semibold)
        let explanation = NSTextField(wrappingLabelWithString: String(localized: """
            Starport can add servers from Cyberduck, Mountain Duck, FileZilla, Transmit, and WinSCP. It doesn't \
            import passwords, so you'll enter them when you connect.
            """))
        for label in [explanation, note] { label.preferredMaxLayoutWidth = Self.width }
        note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        note.textColor = .secondaryLabelColor
        // It can say why something could not be read.
        note.isSelectable = true

        table.addTableColumn(NSTableColumn(identifier: .init("bookmark")))
        table.headerView = nil
        table.rowHeight = 40
        table.selectionHighlightStyle = .none
        table.dataSource = self
        table.delegate = self
        table.setAccessibilityLabel(heading.stringValue)
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false

        all.allowsMixedState = true
        all.target = self
        all.action = #selector(toggleAll)
        choose.title = String(localized: "Choose Files…")
        choose.bezelStyle = .push
        choose.target = self
        choose.action = #selector(chooseFiles)
        done.title = String(localized: "Import")
        done.bezelStyle = .push
        done.keyEquivalent = "\r"
        done.target = self
        done.action = #selector(finish)
        let cancel = NSButton(title: String(localized: "Cancel"), target: self, action: #selector(cancel))
        cancel.keyEquivalent = "\u{1b}"
        let buttons = NSStackView(views: [cancel, done])
        let start = NSStackView(views: [choose, spinner])

        view = NSView()
        let stack = NSStackView(views: [heading, explanation, scroll, all, note])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 12
        for part in [stack, start, buttons] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            stack.topAnchor.constraint(equalTo: view.topAnchor, constant: 20),
            stack.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 20),
            stack.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -20),
            stack.widthAnchor.constraint(equalToConstant: Self.width),
            scroll.widthAnchor.constraint(equalToConstant: Self.width),
            scroll.heightAnchor.constraint(equalToConstant: 240),
            buttons.topAnchor.constraint(equalTo: stack.bottomAnchor, constant: 18),
            buttons.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
            buttons.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -20),
            start.leadingAnchor.constraint(equalTo: stack.leadingAnchor),
            start.centerYAnchor.constraint(equalTo: buttons.centerYAnchor),
        ])
        load(files)
    }

    private func load(_ files: [URL]?) {
        let known = servers.servers.map(\.serverAddress)
        fill([])
        say("")
        choose.isEnabled = false
        spinner.startAnimation(nil)
        loading = Task { [weak self] in
            let result: Result<Bookmarks, any Error>
            do {
                let bookmarks = if let files {
                    try await readBookmarks(files: files.map(\.path), known: known)
                } else {
                    try await findBookmarks(known: known)
                }
                result = .success(bookmarks)
            } catch {
                result = .failure(error)
            }
            self?.loaded(result)
        }
    }

    private func loaded(_ result: Result<Bookmarks, any Error>) {
        spinner.stopAnimation(nil)
        choose.isEnabled = true
        switch result {
        case .success(let bookmarks):
            fill(bookmarks.found)
            blocked = bookmarks.blocked.map { URL(filePath: $0, directoryHint: .isDirectory) }
            let empty = String(localized: """
                There are no new bookmarks. If yours are in another place or on another computer, choose the files.
                """)
            let lines = [bookmarks.found.isEmpty && blocked == nil ? empty : "", bookmarks.note]
            say(lines.filter { !$0.isEmpty }.joined(separator: "\n"))
        case .failure(let error):
            say(error.localizedDescription)
        }
    }

    private func say(_ text: String) {
        note.stringValue = text
        note.isHidden = text.isEmpty
    }

    private func fill(_ bookmarks: [Bookmark]) {
        rows = bookmarks.map { ($0, true) }
        table.reloadData()
        changed()
    }

    private func changed() {
        let count = rows.count { $0.isChosen }
        all.isHidden = rows.count < 2
        all.state = count == 0 ? .off : count == rows.count ? .on : .mixed
        done.isEnabled = count > 0
    }

    @objc private func toggleAll() {
        // A click also leads to the state in between, which only says that there are some of each.
        let isChosen = !rows.allSatisfy(\.isChosen)
        for index in rows.indices { rows[index].isChosen = isChosen }
        table.reloadData()
        changed()
    }

    @objc private func toggle(_ box: NSButton) {
        let row = table.row(for: box)
        guard rows.indices.contains(row) else { return }
        rows[row].isChosen = box.state == .on
        changed()
    }

    @objc private func chooseFiles() {
        guard let window = view.window else { return }
        let panel = NSOpenPanel()
        panel.message = String(localized: "Choose files with bookmarks, or their folder.")
        panel.prompt = String(localized: "Choose")
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = true
        // Without a selection, this is what gets chosen.
        if let blocked { panel.directoryURL = blocked }
        // Most apps have them in a hidden folder.
        panel.showsHiddenFiles = true
        panel.beginSheetModal(for: window) { [weak self] response in
            if response == .OK { self?.load(panel.urls) }
        }
    }

    @objc private func finish() {
        do {
            try servers.add(rows.filter(\.isChosen).map { SavedServer(name: $0.bookmark.name).at($0.bookmark.address) })
            dismiss(nil)
        } catch {
            guard let window = view.window else { return }
            let alert = NSAlert(error: error)
            alert.messageText = String(localized: "Couldn't Import the Bookmarks")
            alert.informativeText = error.localizedDescription
            alert.beginSheetModal(for: window)
        }
    }

    @objc private func cancel() {
        loading?.cancel()
        dismiss(nil)
    }
}

extension ImportSheetController: NSTableViewDataSource, NSTableViewDelegate {
    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, viewFor column: NSTableColumn?, row: Int) -> NSView? {
        let (bookmark, isChosen) = rows[row]
        let box = NSButton(checkboxWithTitle: "", target: self, action: #selector(toggle))
        box.state = isChosen ? .on : .off
        box.setAccessibilityLabel(bookmark.title)
        let title = NSTextField(labelWithString: bookmark.title)
        let detail = NSTextField(labelWithString: bookmark.detail)
        detail.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        detail.textColor = .secondaryLabelColor
        for label in [title, detail] {
            label.lineBreakMode = .byTruncatingTail
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        let texts = NSStackView(views: [title, detail])
        texts.orientation = .vertical
        texts.alignment = .leading
        texts.spacing = 1
        let content = NSStackView(views: [box, texts])
        content.toolTip = bookmark.detail
        content.edgeInsets = NSEdgeInsets(top: 0, left: 4, bottom: 0, right: 4)
        return content
    }
}
