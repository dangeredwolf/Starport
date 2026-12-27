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
    /// macOS keeps the data of other apps from us, but choosing it in a panel allows it. While there is any, the
    /// sheet explains how to do that for the first one instead of showing the list.
    private var blocked: [BlockedFolder] = []
    /// What to say about the bookmarks that are not in the list.
    private var remarks: [String] = []
    private let scroll = NSScrollView()
    private let guide = NSStackView()
    private let guideTitle = NSTextField(wrappingLabelWithString: "")
    private let open = NSButton()
    private let skip = NSButton()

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
        open.title = String(localized: "Open Folder…")
        open.bezelStyle = .push
        open.keyEquivalent = "\r"
        open.target = self
        open.action = #selector(openBlocked)
        skip.title = String(localized: "Skip")
        skip.bezelStyle = .push
        skip.target = self
        skip.action = #selector(skipBlocked)
        buildGuide()
        let buttons = NSStackView(views: [cancel, skip, open, done])
        let start = NSStackView(views: [choose, spinner])

        view = NSView()
        let stack = NSStackView(views: [heading, explanation, scroll, guide, all, note])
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
            guide.widthAnchor.constraint(equalToConstant: Self.width),
            guide.heightAnchor.constraint(equalToConstant: 240),
            buttons.topAnchor.constraint(equalTo: stack.bottomAnchor, constant: 18),
            buttons.trailingAnchor.constraint(equalTo: stack.trailingAnchor),
            buttons.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -20),
            start.leadingAnchor.constraint(equalTo: stack.leadingAnchor),
            start.centerYAnchor.constraint(equalTo: buttons.centerYAnchor),
        ])
        load(files)
    }

    /// How to give us access to the bookmarks of another app. It takes the place of the list.
    private func buildGuide() {
        let icon = NSImageView(image: NSWorkspace.shared.icon(for: .folder))
        icon.setAccessibilityElement(false)
        guideTitle.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
        let reason = NSTextField(wrappingLabelWithString: String(localized: """
            macOS protects the data of other apps, so Starport needs your permission to read them.
            """))
        reason.textColor = .secondaryLabelColor
        let steps = [
            String(localized: "Click “Open Folder…” below."),
            String(localized: "In the panel that appears, click “Open”. You don't need to select anything."),
            String(localized: "Choose which bookmarks to import."),
        ]
        let rows = steps.enumerated().map { index, step in
            let number = NSTextField(labelWithString: "\((index + 1).formatted()).")
            number.font = .monospacedDigitSystemFont(ofSize: NSFont.systemFontSize, weight: .semibold)
            number.setContentHuggingPriority(.required, for: .horizontal)
            number.setContentCompressionResistancePriority(.required, for: .horizontal)
            let text = NSTextField(wrappingLabelWithString: step)
            text.preferredMaxLayoutWidth = Self.width - 30
            let row = NSStackView(views: [number, text])
            row.alignment = .firstBaseline
            return row
        }
        for label in [guideTitle, reason] { label.preferredMaxLayoutWidth = Self.width - 60 }
        let texts = NSStackView(views: [guideTitle, reason])
        texts.orientation = .vertical
        texts.alignment = .leading
        texts.spacing = 4
        let top = NSStackView(views: [icon, texts])
        top.spacing = 12
        guide.setViews([top] + rows, in: .center)
        guide.orientation = .vertical
        guide.alignment = .leading
        guide.spacing = 10
        guide.setCustomSpacing(20, after: top)
        guide.isHidden = true
        NSLayoutConstraint.activate([
            icon.widthAnchor.constraint(equalToConstant: 48),
            icon.heightAnchor.constraint(equalToConstant: 48),
        ])
    }

    /// With `granted`, the files are what the user chose to give us access to that folder, so they add to what has
    /// been found. Otherwise they replace it.
    func load(_ files: [URL]?, granted: BlockedFolder? = nil) {
        let known = servers.servers.map(\.serverAddress)
        say("")
        for button in [choose, open, skip, done] { button.isEnabled = false }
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
            self?.loaded(result, granted: granted)
        }
    }

    private func loaded(_ result: Result<Bookmarks, any Error>, granted: BlockedFolder?) {
        spinner.stopAnimation(nil)
        for button in [choose, open, skip] { button.isEnabled = true }
        switch result {
        case .success(let bookmarks):
            show(bookmarks, granted: granted)
        case .failure(let error):
            changed()
            say(error.localizedDescription)
        }
    }

    func show(_ bookmarks: Bookmarks, granted: BlockedFolder? = nil) {
        if let granted {
            if bookmarks.found.isEmpty && bookmarks.note.isEmpty {
                changed()
                return say(String(localized: "There are no bookmarks of \(granted.app) in this folder."))
            }
            blocked.removeAll { $0 == granted }
            let new = bookmarks.found.filter { bookmark in
                !rows.contains { row in
                    row.bookmark.name == bookmark.name && row.bookmark.address.folder == bookmark.address.folder
                        && row.bookmark.address.isSameConnection(other: bookmark.address)
                }
            }
            rows += new.map { ($0, true) }
            remarks.append(bookmarks.note)
        } else {
            blocked = bookmarks.blocked
            rows = bookmarks.found.map { ($0, true) }
            remarks = [bookmarks.note]
        }
        table.reloadData()
        changed()
        summarize()
    }

    /// Says what is not in the list, once the list is what the user sees.
    private func summarize() {
        guard blocked.isEmpty else { return say("") }
        let empty = String(localized: """
            There are no new bookmarks. If yours are in another place or on another computer, choose the files.
            """)
        say(((rows.isEmpty ? [empty] : []) + remarks).filter { !$0.isEmpty }.joined(separator: "\n"))
    }

    private func say(_ text: String) {
        note.stringValue = text
        note.isHidden = text.isEmpty
    }

    private func changed() {
        let count = rows.count { $0.isChosen }
        let isBlocked = !blocked.isEmpty
        if let app = blocked.first?.app {
            guideTitle.stringValue = String(localized: "Allow Access to the Bookmarks of \(app)")
        }
        guide.isHidden = !isBlocked
        scroll.isHidden = isBlocked
        open.isHidden = !isBlocked
        done.isHidden = isBlocked
        // Only if it leads to something else.
        skip.isHidden = !isBlocked || (rows.isEmpty && blocked.count < 2)
        all.isHidden = isBlocked || rows.count < 2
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
        // Most apps have them in a hidden folder.
        panel.showsHiddenFiles = true
        panel.beginSheetModal(for: window) { [weak self] response in
            if response == .OK { self?.load(panel.urls) }
        }
    }

    @objc private func openBlocked() {
        guard let window = view.window, let folder = blocked.first else { return }
        let panel = NSOpenPanel()
        panel.message = String(localized: """
            This is the folder with the bookmarks of \(folder.app). Click “Open” to let Starport read them.
            """)
        panel.prompt = String(localized: "Open")
        // Without a selection, the folder it shows is what gets chosen. A single file would not be enough.
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.directoryURL = URL(filePath: folder.folder, directoryHint: .isDirectory)
        panel.showsHiddenFiles = true
        panel.beginSheetModal(for: window) { [weak self] response in
            if response == .OK { self?.load(panel.urls, granted: folder) }
        }
    }

    @objc private func skipBlocked() {
        blocked.removeFirst()
        changed()
        summarize()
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
