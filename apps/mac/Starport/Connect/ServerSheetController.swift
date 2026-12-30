import AppKit

/// Asks how to reach a server, to connect to a new one or change a saved one.
final class ServerSheetController: NSViewController, NSTextFieldDelegate {
    /// The server, and whether to keep it in the sidebar.
    var onDone: (SavedServer, Bool) -> Void = { _, _ in }
    let isEditing: Bool
    private var draft: ServerDraft
    private let servers: ServerList
    let through: JumpFields

    let protocolMenu = NSPopUpButton()
    let encryption = NSPopUpButton()
    private var encryptionRow: NSGridRow?
    private var regionRow: NSGridRow?
    private var sshKeyRow: NSGridRow?
    private var throughRow: NSGridRow?
    private var jumpHostRow: NSGridRow?
    private var routeRow: NSGridRow?
    private let route = NSTextField(wrappingLabelWithString: "")
    private let hostLabel = NSTextField(labelWithString: "")
    private let userLabel = NSTextField(labelWithString: "")
    private let folderLabel = NSTextField(labelWithString: "")
    let host = NSTextField()
    let port = NSTextField()
    let user = NSTextField()
    let sshKey = NSTextField()
    let folder = NSTextField()
    let region = NSTextField()
    let name = NSTextField()
    let icon = NSPopUpButton()
    let iconColor = NSPopUpButton()
    let keep = NSButton(checkboxWithTitle: String(localized: "Keep in sidebar"), target: nil, action: nil)
    let guards = NSButton(checkboxWithTitle: "", target: nil, action: nil)
    let done = NSButton()
    private let note = NSTextField(wrappingLabelWithString: "")

    /// Those in `servers` can be chosen for the way there.
    init(editing server: SavedServer?, in servers: ServerList) {
        isEditing = server != nil
        self.servers = servers
        draft = ServerDraft(server ?? SavedServer(), in: servers)
        through = JumpFields(draft.jumps)
        super.init(nibName: nil, bundle: nil)
    }

    /// For a new one, with what is known about it filled in.
    init(connectingTo server: SavedServer, in servers: ServerList) {
        isEditing = false
        self.servers = servers
        draft = ServerDraft(server, in: servers)
        through = JumpFields(draft.jumps)
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        let heading = NSTextField(
            labelWithString: isEditing ? String(localized: "Edit Server") : String(localized: "Connect to Server"))
        heading.font = .systemFont(ofSize: 15, weight: .semibold)

        protocolMenu.addItems(withTitles: ServerDraft.Family.allCases.map(\.title))
        protocolMenu.target = self
        protocolMenu.action = #selector(protocolChanged)
        encryption.target = self
        encryption.action = #selector(kindChanged)
        host.delegate = self
        port.delegate = self
        user.delegate = self
        port.widthAnchor.constraint(equalToConstant: 64).isActive = true
        region.placeholderString = String(localized: "Automatic")
        sshKey.placeholderString = String(localized: "Automatic")
        sshKey.delegate = self
        sshKey.lineBreakMode = .byTruncatingHead
        name.placeholderString = String(localized: "Optional")
        ServerIcon.menuItems(selected: draft.icon).forEach { icon.menu?.addItem($0) }
        icon.target = self
        icon.action = #selector(iconChanged)
        ServerColor.menuItems(selected: draft.iconColor).forEach { iconColor.menu?.addItem($0) }
        iconColor.target = self
        iconColor.action = #selector(iconColorChanged)
        keep.state = .on
        keep.isHidden = isEditing
        keep.target = self
        keep.action = #selector(keepChanged)
        guards.title = PresenceCheck.method == String(localized: "Touch ID")
            ? String(localized: "Require Touch ID or password to connect")
            : String(localized: "Require password to connect")
        guards.toolTip = String(localized: "The password of your account on this Mac, not that of the server.")
        note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        note.textColor = .secondaryLabelColor

        through.onChange = { [weak self] in
            self?.read()
            self?.validate()
        }
        route.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        route.textColor = .secondaryLabelColor
        route.preferredMaxLayoutWidth = 320

        let address = NSStackView(views: [host, NSTextField(labelWithString: String(localized: "Port:")), port])
        address.spacing = 6
        let choose = NSButton(title: String(localized: "Choose…"), target: self, action: #selector(chooseKey))
        let key = NSStackView(views: [sshKey, choose])
        key.spacing = 6
        let grid = NSGridView(views: [
            [label(String(localized: "Protocol:")), protocolMenu],
            [label(String(localized: "Encryption:")), encryption],
            [hostLabel, address],
            [userLabel, user],
            [label(String(localized: "SSH key:")), key],
            [folderLabel, folder],
            [label(String(localized: "Region:")), region],
            [label(String(localized: "Connect through:")), through.menu],
            [label(String(localized: "Jump host:")), through.other],
            [NSGridCell.emptyContentView, route],
            [label(String(localized: "Name:")), name],
            [label(String(localized: "Icon:")), icon],
            [label(String(localized: "Icon color:")), iconColor],
            [NSGridCell.emptyContentView, keep],
            [NSGridCell.emptyContentView, guards],
            [NSGridCell.emptyContentView, note],
        ])
        encryptionRow = grid.cell(for: encryption)?.row
        regionRow = grid.cell(for: region)?.row
        sshKeyRow = grid.cell(for: key)?.row
        throughRow = grid.cell(for: through.menu)?.row
        jumpHostRow = grid.cell(for: through.other)?.row
        routeRow = grid.cell(for: route)?.row
        grid.rowSpacing = 10
        grid.columnSpacing = 8
        grid.rowAlignment = .firstBaseline
        grid.column(at: 0).xPlacement = .trailing
        grid.column(at: 1).width = 320
        for field in [address, user, key, folder, region, through.other, name] {
            field.widthAnchor.constraint(equalToConstant: 320).isActive = true
        }
        note.preferredMaxLayoutWidth = 320

        done.title = isEditing ? String(localized: "Save") : String(localized: "Connect")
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
        fill()
    }

    override func viewDidAppear() {
        view.window?.makeFirstResponder(host)
    }

    private func label(_ text: String) -> NSTextField { NSTextField(labelWithString: text) }

    private func fill() {
        select(draft.kind)
        host.stringValue = draft.host
        port.stringValue = draft.port
        user.stringValue = draft.user
        sshKey.stringValue = draft.sshKey ?? ""
        folder.stringValue = draft.folder
        region.stringValue = draft.region
        name.stringValue = draft.name
        guards.state = draft.isGuarded ? .on : .off
        icon.selectItem(at: draft.icon.map { icon.indexOfItem(withRepresentedObject: $0) } ?? 0)
        iconColor.selectItem(at: draft.iconColor.map { iconColor.indexOfItem(withRepresentedObject: $0) } ?? 0)
        kindChanged()
    }

    private var family: ServerDraft.Family { ServerDraft.Family.allCases[protocolMenu.indexOfSelectedItem] }

    private func select(_ kind: SavedServer.Kind) {
        protocolMenu.selectItem(at: ServerDraft.Family.allCases.firstIndex { $0.kinds.contains(kind) } ?? 0)
        encryption.removeAllItems()
        encryption.addItems(withTitles: family.kinds.map(\.encryption))
        encryption.selectItem(at: family.kinds.firstIndex(of: kind) ?? 0)
    }

    @objc private func protocolChanged() {
        // The first is the safest.
        select(family.kinds[0])
        kindChanged()
    }

    @objc private func kindChanged() {
        read()
        let kind = draft.kind
        encryptionRow?.isHidden = family.kinds.count == 1
        regionRow?.isHidden = !kind.isS3
        sshKeyRow?.isHidden = kind != .sftp
        hostLabel.stringValue = kind.isS3 ? String(localized: "Endpoint:") : String(localized: "Server:")
        userLabel.stringValue = kind.isS3
            ? String(localized: "Access key:")
            : kind == .nfs ? String(localized: "User ID:")
            : String(localized: "User:")
        folderLabel.stringValue = kind.isS3
            ? String(localized: "Bucket:")
            : kind.isSMB ? String(localized: "Share:")
            : String(localized: "Folder:")
        port.placeholderString = String(kind.defaultPort)
        host.placeholderString = switch kind {
        case .sftp: String(localized: "example.com")
        case .ftpTLS, .ftpImplicitTLS, .ftpUnencrypted, .webDAV, .webDAVUnencrypted, .nfs: "example.com"
        case .s3, .s3Unencrypted: SavedServer.amazon
        case .smb, .smbUnencrypted: "example.local"
        }
        user.placeholderString = switch kind {
        case .sftp: String(localized: "\(NSUserName())")
        case .smb: String(localized: "Required")
        case .smbUnencrypted: String(localized: "Guest")
        case .nfs: String(localized: "Your own (\(String(getuid())))")
        default: String(localized: "Anonymous")
        }
        folder.placeholderString = draft.folderHint
        note.stringValue = draft.note
        note.textColor = kind.isRisky ? .systemRed : .secondaryLabelColor
        validate()
    }

    func controlTextDidChange(_ notification: Notification) {
        read()
        if draft.host != host.stringValue {
            // Someone pasted a whole address.
            fill()
        } else if notification.object as? NSTextField === sshKey {
            // What is tried first depends on it.
            kindChanged()
        }
        validate()
    }

    /// Takes over what the form says now.
    private func read() {
        draft.kind = family.kinds[encryption.indexOfSelectedItem]
        draft.port = port.stringValue
        draft.user = user.stringValue
        draft.folder = folder.stringValue
        draft.region = region.stringValue
        let key = sshKey.stringValue.trimmingCharacters(in: .whitespaces)
        draft.sshKey = key.isEmpty ? nil : key
        draft.name = name.stringValue
        draft.isGuarded = guards.state == .on && guards.isEnabled
        draft.jumps = through.draft
        // Last, as a whole address in there takes the place of some of the others.
        draft.host = host.stringValue
    }

    /// It goes by the servers in the sidebar.
    @objc private func keepChanged() { guards.isEnabled = keep.state == .on }

    @objc private func iconChanged() { draft.icon = icon.selectedItem?.representedObject as? ServerIcon }

    @objc private func iconColorChanged() {
        draft.iconColor = iconColor.selectedItem?.representedObject as? ServerColor
    }

    @objc private func chooseKey() {
        guard let window = view.window else { return }
        let panel = NSOpenPanel()
        panel.message = String(localized: "Choose a private key.")
        panel.prompt = String(localized: "Choose")
        // Keys usually are in a hidden folder.
        panel.showsHiddenFiles = true
        panel.treatsFilePackagesAsDirectories = true
        #if MAC_APP_STORE
        let usual = SandboxAccess.usualSSHFolder
        #else
        let usual = URL.homeDirectory.appending(path: ".ssh")
        #endif
        if FileManager.default.fileExists(atPath: usual.path) { panel.directoryURL = usual }
        panel.beginSheetModal(for: window) { [weak self] response in
            guard response == .OK, let file = panel.url else { return }
            self?.use(key: file)
        }
    }

    func use(key file: URL) {
        #if MAC_APP_STORE
        sshKey.stringValue = file.path
        #else
        // This way it also works for the same person on another Mac.
        sshKey.stringValue = (file.path as NSString).abbreviatingWithTildeInPath
        #endif
        kindChanged()
    }

    private func validate() {
        done.isEnabled = draft.isComplete
        throughRow?.isHidden = !draft.kind.canJump
        jumpHostRow?.isHidden = !draft.kind.canJump || !draft.jumps.isOther
        let way = servers.route(to: draft.server)
        routeRow?.isHidden = way == nil
        route.stringValue = way ?? ""
    }

    @objc private func finish() {
        read()
        dismiss(nil)
        #if MAC_APP_STORE
        if let path = draft.server.sshKey, isEditing || keep.state == .on {
            SandboxAccess.current?.remember([URL(filePath: path)], for: SandboxAccess.keys)
        }
        #endif
        onDone(draft.server, isEditing || keep.state == .on)
    }

    @objc private func cancel() { dismiss(nil) }
}
