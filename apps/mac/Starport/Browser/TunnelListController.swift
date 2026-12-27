import AppKit
import StarportCore

/// The SSH tunnels, below the servers. Not there as long as there are none.
final class TunnelListController: NSViewController {
    private let app: AppContext
    private let table = NSTableView()
    private let observers = Observers()
    private var reports: [TunnelReport] = []
    private var height: NSLayoutConstraint?

    /// Without a tunnel, to set up a new one.
    var onEdit: (SavedTunnel?) -> Void = { _ in }

    init(app: AppContext) {
        self.app = app
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let heading = NSTextField(labelWithString: String(localized: "Tunnels"))
        heading.font = .systemFont(ofSize: NSFont.smallSystemFontSize, weight: .semibold)
        heading.textColor = .secondaryLabelColor
        let add = NSButton(
            image: NSImage(systemSymbolName: "plus", accessibilityDescription: String(localized: "New SSH Tunnel…"))!,
            target: self, action: #selector(add))
        add.isBordered = false
        add.toolTip = String(localized: "New SSH Tunnel…")
        add.contentTintColor = .secondaryLabelColor

        table.addTableColumn(NSTableColumn(identifier: .init("tunnel")))
        table.headerView = nil
        table.style = .sourceList
        table.selectionHighlightStyle = .none
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(edit)
        table.setAccessibilityLabel(heading.stringValue)
        table.menu = NSMenu()
        table.menu?.delegate = self
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.drawsBackground = false

        view = NSView()
        for part in [heading, add, scroll] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        let height = scroll.heightAnchor.constraint(equalToConstant: 0)
        self.height = height
        NSLayoutConstraint.activate([
            heading.topAnchor.constraint(equalTo: view.topAnchor, constant: 6),
            heading.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 18),
            add.centerYAnchor.constraint(equalTo: heading.centerYAnchor),
            add.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -14),
            scroll.topAnchor.constraint(equalTo: heading.bottomAnchor, constant: 2),
            scroll.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            scroll.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            height,
        ])
        observers.observe(Tunnels.didChange) { [weak self] _ in self?.reload() }
        // They show the names of servers.
        observers.observe(ServerList.didChange, from: app.servers) { [weak self] _ in self?.reload() }
        reload()
    }

    private func reload() {
        let reports = app.tunnels.reports
        guard reports != self.reports || reports.isEmpty else { return }
        self.reports = reports
        view.isHidden = reports.isEmpty
        table.reloadData()
        // From some number on, servers matter more.
        let rows = reports.indices.map { tableView(table, heightOfRow: $0) + table.intercellSpacing.height }
        height?.constant = min(rows.reduce(0, +), 260)
    }

    private var clicked: TunnelReport? {
        reports.indices.contains(table.clickedRow) ? reports[table.clickedRow] : nil
    }

    private func toggle(_ report: TunnelReport) {
        if report.isActive { app.tunnels.stop(report.tunnel.id) } else { app.tunnels.start(report.tunnel.id) }
    }

    @objc private func add() { onEdit(nil) }
    @objc private func edit() { if let clicked { onEdit(clicked.tunnel) } }
    @objc private func toggleClicked() { clicked.map(toggle) }

    @objc private func copyAddress() {
        guard let address = clicked?.localAddress else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(address, forType: .string)
    }

    @objc private func showProblem() {
        guard let clicked, let problem = clicked.problem, let window = view.window else { return }
        let alert = NSAlert()
        alert.messageText = clicked.title
        alert.informativeText = problem
        alert.beginSheetModal(for: window)
    }

    @objc private func removeClicked() {
        guard let clicked, let window = view.window else { return }
        let alert = NSAlert()
        alert.messageText = String(localized: "Remove the tunnel “\(clicked.title)”?")
        alert.addButton(withTitle: String(localized: "Remove"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.beginSheetModal(for: window) { [app] response in
            guard response == .alertFirstButtonReturn else { return }
            do { try app.tunnels.remove(clicked.tunnel.id) } catch { NSAlert(error: error).runModal() }
        }
    }
}

extension TunnelListController: NSTableViewDataSource, NSTableViewDelegate, NSMenuDelegate {
    func numberOfRows(in tableView: NSTableView) -> Int { reports.count }

    func tableView(_ tableView: NSTableView, heightOfRow row: Int) -> CGFloat {
        CGFloat(8 + 17 + 14 * TunnelCell.details(of: reports[row]).count)
    }

    func tableView(_ tableView: NSTableView, viewFor column: NSTableColumn?, row: Int) -> NSView? {
        let report = reports[row]
        return TunnelCell(report) { [weak self] in self?.toggle(report) }
    }

    func tableView(_ tableView: NSTableView, shouldSelectRow row: Int) -> Bool { false }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        guard let report = clicked else { return }
        func add(_ title: String, _ action: Selector) {
            menu.addItem(withTitle: title, action: action, keyEquivalent: "").target = self
        }
        add(
            report.isActive ? String(localized: "Disconnect") : String(localized: "Connect"), #selector(toggleClicked))
        if report.localAddress != nil { add(String(localized: "Copy Local Address"), #selector(copyAddress)) }
        if report.problem != nil { add(String(localized: "Show Problem…"), #selector(showProblem)) }
        menu.addItem(.separator())
        add(String(localized: "Edit…"), #selector(edit))
        add(String(localized: "Remove…"), #selector(removeClicked))
    }
}

private final class TunnelCell: NSView {
    private let onToggle: () -> Void

    /// The lines below the title. The last one may be about how it is doing, if that is not obvious.
    static func details(of report: TunnelReport) -> [String] {
        let isFine = report.problem == nil && (report.phase == .connected || report.phase == .stopped)
        return report.summary.split(separator: "\n").map(String.init) + (isFine ? [] : [report.status])
    }

    init(_ report: TunnelReport, onToggle: @escaping () -> Void) {
        self.onToggle = onToggle
        super.init(frame: .zero)
        let icon = NSImageView(
            image: NSImage(systemSymbolName: "point.3.connected.trianglepath.dotted", accessibilityDescription: nil)
                ?? NSImage())
        icon.contentTintColor = report.phase == .connected ? .controlAccentColor : .secondaryLabelColor
        let hasProblem = report.problem != nil || report.phase == .failed || report.phase == .waiting
        let details = Self.details(of: report)
        let summaryCount = report.summary.split(separator: "\n").count
        let lines = ([report.title] + details).enumerated().map { index, text in
            let label = NSTextField(labelWithString: text)
            label.lineBreakMode = .byTruncatingTail
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            if index > 0 {
                label.font = .systemFont(ofSize: 10)
                label.textColor = index > summaryCount && hasProblem ? .systemOrange : .secondaryLabelColor
            }
            return label
        }
        let text = NSStackView(views: lines)
        text.orientation = .vertical
        text.alignment = .leading
        text.spacing = 1
        let title = report.isActive ? String(localized: "Disconnect") : String(localized: "Connect")
        let button = NSButton(
            image: NSImage(
                systemSymbolName: report.isActive ? "eject.fill" : "play.fill", accessibilityDescription: title)!,
            target: self, action: #selector(toggle))
        button.isBordered = false
        button.controlSize = .small
        button.contentTintColor = .secondaryLabelColor
        button.toolTip = title
        button.setContentHuggingPriority(.required, for: .horizontal)
        toolTip = [report.summary, [report.status, report.problem ?? ""].joined(separator: " ")]
            .joined(separator: "\n").trimmingCharacters(in: .whitespaces)
        for part in [icon, text, button] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        NSLayoutConstraint.activate([
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 20),
            text.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            text.centerYAnchor.constraint(equalTo: centerYAnchor),
            text.trailingAnchor.constraint(lessThanOrEqualTo: button.leadingAnchor, constant: -4),
            button.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -4),
            button.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    @objc private func toggle() { onToggle() }
}
