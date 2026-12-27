import AppKit
import StarportCore

/// Sets up an SSH tunnel, or changes one that is there.
final class TunnelSheetController: NSViewController {
    private static let kinds: [ForwardKind] = [.local, .remote, .dynamic]
    private static let width: CGFloat = 340

    /// The fields for one port.
    final class PortFields: NSObject {
        let view: NSStackView
        let kind = NSPopUpButton()
        let listen = NSTextField()
        let destination = NSTextField()
        let remove = NSButton()
        private let arrow = NSTextField(labelWithString: "→")
        private let onRemove: (PortFields) -> Void

        init(_ forward: TunnelForward, onRemove: @escaping (PortFields) -> Void) {
            self.onRemove = onRemove
            kind.addItems(withTitles: [
                String(localized: "To a remote service"), String(localized: "From the server to this Mac"),
                String(localized: "SOCKS5 proxy"),
            ])
            kind.selectItem(at: TunnelSheetController.kinds.firstIndex(of: forward.kind) ?? 0)
            kind.setAccessibilityLabel(String(localized: "Port leads"))
            listen.stringValue = forward.listen
            listen.toolTip = String(
                localized: "Enter an address as well, like 0.0.0.0:8080, to let other devices connect.")
            destination.stringValue = forward.destination
            destination.setAccessibilityLabel(String(localized: "Destination"))
            remove.image = NSImage(
                systemSymbolName: "minus.circle", accessibilityDescription: String(localized: "Remove"))
            remove.isBordered = false
            remove.toolTip = String(localized: "Remove")
            let first = NSStackView(views: [kind, remove])
            let second = NSStackView(views: [listen, arrow, destination])
            second.spacing = 6
            view = NSStackView(views: [first, second])
            for stack in [first, second, view] { stack.distribution = .fill }
            view.orientation = .vertical
            view.alignment = .leading
            view.spacing = 6
            super.init()
            kind.target = self
            kind.action = #selector(kindChanged)
            remove.target = self
            remove.action = #selector(removeClicked)
            kind.setContentHuggingPriority(.defaultLow, for: .horizontal)
            listen.widthAnchor.constraint(equalToConstant: 120).isActive = true
            for row in [first, second] {
                row.widthAnchor.constraint(equalToConstant: TunnelSheetController.width).isActive = true
            }
            kindChanged()
        }

        private var chosen: ForwardKind { TunnelSheetController.kinds[max(kind.indexOfSelectedItem, 0)] }

        @objc private func kindChanged() {
            let isRemote = chosen == .remote
            listen.placeholderString = isRemote
                ? String(localized: "Server port") : String(localized: "Local port")
            listen.setAccessibilityLabel(listen.placeholderString)
            destination.placeholderString = isRemote ? "localhost:3000" : "database.internal:5432"
            destination.isHidden = chosen == .dynamic
            arrow.isHidden = destination.isHidden
        }

        @objc private func removeClicked() { onRemove(self) }

        func focus() { view.window?.makeFirstResponder(destination.isHidden ? listen : destination) }

        func read() -> TunnelForward {
            TunnelForward(
                kind: chosen, listen: listen.stringValue,
                destination: chosen == .dynamic ? "" : destination.stringValue, isExposed: false)
        }
    }

    private let tunnels: Tunnels
    private let tunnel: SavedTunnel
    private let isNew: Bool
    let server: JumpFields
    let name = NSTextField()
    let starts = NSButton(
        checkboxWithTitle: String(localized: "Connect when Starport starts"), target: nil, action: nil)
    let done = NSButton()
    private(set) var ports: [PortFields] = []
    private let portStack = NSStackView()
    private var otherRow: NSGridRow?
    private var isFinishing = false

    init(_ tunnel: SavedTunnel?, tunnels: Tunnels) {
        self.tunnels = tunnels
        isNew = tunnel == nil
        self.tunnel = tunnel ?? Tunnels.new()
        server = JumpFields(JumpDraft(tunnels.servers(for: self.tunnel)))
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let heading = NSTextField(
            labelWithString: isNew ? String(localized: "New SSH Tunnel") : String(localized: "Edit SSH Tunnel"))
        heading.font = .systemFont(ofSize: 15, weight: .semibold)
        name.stringValue = tunnel.name
        name.placeholderString = String(localized: "Optional")
        starts.state = tunnel.startsWithApp ? .on : .off
        portStack.orientation = .vertical
        portStack.alignment = .leading
        portStack.spacing = 12
        let addPort = NSButton(title: String(localized: "Add Another Port"), target: self, action: #selector(addPort))
        addPort.controlSize = .small

        func label(_ text: String) -> NSTextField { NSTextField(labelWithString: text) }
        let grid = NSGridView(views: [
            [label(String(localized: "SSH server:")), server.menu],
            [NSGridCell.emptyContentView, server.other],
            [label(String(localized: "Ports:")), portStack],
            [NSGridCell.emptyContentView, addPort],
            [label(String(localized: "Name:")), name],
            [NSGridCell.emptyContentView, starts],
        ])
        otherRow = grid.cell(for: server.other)?.row
        grid.rowSpacing = 10
        grid.columnSpacing = 8
        grid.rowAlignment = .firstBaseline
        grid.column(at: 0).xPlacement = .trailing
        grid.column(at: 1).width = Self.width
        for field in [server.other, name] {
            field.widthAnchor.constraint(equalToConstant: Self.width).isActive = true
        }

        done.title = isNew ? String(localized: "Connect") : String(localized: "Save")
        done.bezelStyle = .push
        done.keyEquivalent = "\r"
        done.target = self
        done.action = #selector(finish)
        let cancel = NSButton(title: String(localized: "Cancel"), target: self, action: #selector(cancel))
        cancel.keyEquivalent = "\u{1b}"
        let buttons = NSStackView(views: [cancel, done])

        view = NSView()
        for part in [heading, grid, buttons] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            heading.topAnchor.constraint(equalTo: view.topAnchor, constant: 20),
            heading.leadingAnchor.constraint(equalTo: grid.leadingAnchor),
            grid.topAnchor.constraint(equalTo: heading.bottomAnchor, constant: 18),
            grid.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 20),
            grid.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -20),
            buttons.topAnchor.constraint(equalTo: grid.bottomAnchor, constant: 18),
            buttons.trailingAnchor.constraint(equalTo: grid.trailingAnchor),
            buttons.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -20),
        ])
        for forward in tunnel.forwards { add(forward) }
        server.onChange = { [weak self] in self?.showOther() }
        showOther()
    }

    override func viewDidAppear() {
        ports.first?.focus()
    }

    private func showOther() { otherRow?.isHidden = !server.draft.isOther }

    @objc private func addPort() {
        add(Tunnels.newForward)
        ports.last?.focus()
    }

    private func add(_ forward: TunnelForward) {
        let port = PortFields(forward) { [weak self] port in
            self?.ports.removeAll { $0 === port }
            port.view.removeFromSuperview()
            self?.showRemove()
        }
        ports.append(port)
        portStack.addArrangedSubview(port.view)
        showRemove()
    }

    /// There has to be one.
    private func showRemove() { ports.forEach { $0.remove.isHidden = ports.count == 1 } }

    @objc private func finish() {
        guard let window = view.window, !isFinishing else { return }
        isFinishing = true
        Task {
            defer { isFinishing = false }
            do {
                let edited = try read()
                // There is no point in asking about one that could not be saved anyway.
                try tunnels.check(edited)
                guard await mayExpose(edited, in: window) else { return }
                try save(edited)
            } catch {
                let alert = NSAlert(error: error)
                alert.messageText = String(localized: "Couldn't Save the Tunnel")
                alert.informativeText = error.localizedDescription
                await alert.beginSheetModal(for: window)
            }
        }
    }

    /// Asks unless the user has agreed to the same before.
    private func mayExpose(_ edited: SavedTunnel, in window: NSWindow) async -> Bool {
        if edited.forwards.allSatisfy({ !$0.isExposed || tunnel.forwards.contains($0) }) { return true }
        let alert = NSAlert()
        alert.alertStyle = .critical
        alert.messageText = String(localized: "Let other devices connect?")
        alert.informativeText = String(localized: """
            Anyone who can reach the address you entered will be able to use this tunnel. To use it only \
            on the same computer, enter just a port.
            """)
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.addButton(withTitle: String(localized: "Allow")).hasDestructiveAction = true
        return await alert.beginSheetModal(for: window) == .alertSecondButtonReturn
    }

    /// Only to be saved once the user has agreed to those that are open to others.
    private func read() throws -> SavedTunnel {
        SavedTunnel(
            id: tunnel.id, name: name.stringValue.trimmingCharacters(in: .whitespaces),
            through: try server.draft.read(),
            forwards: ports.map { $0.read() }.map {
                TunnelForward(
                    kind: $0.kind, listen: $0.listen, destination: $0.destination, isExposed: $0.isOpenToOthers())
            },
            startsWithApp: starts.state == .on)
    }

    private func save(_ edited: SavedTunnel) throws {
        try tunnels.save(edited)
        dismiss(nil)
        if isNew { tunnels.start(tunnel.id) }
    }

    @objc private func cancel() { dismiss(nil) }
}
