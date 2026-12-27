import AppKit
import StarportCore

/// The file list with the path below it, or a message where the files would be.
final class ContentViewController: NSViewController {
    private let files: FileListViewController
    let pathBar = PathBar()
    let message = MessageView()
    let warning = WarningBar()

    init(files: FileListViewController) {
        self.files = files
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func loadView() {
        view = NSView()
        addChild(files)
        for part in [files.view, message, warning, pathBar] {
            part.translatesAutoresizingMaskIntoConstraints = false
            view.addSubview(part)
        }
        NSLayoutConstraint.activate([
            files.view.topAnchor.constraint(equalTo: view.topAnchor),
            files.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            files.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            files.view.bottomAnchor.constraint(equalTo: warning.topAnchor),
            warning.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            warning.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            warning.bottomAnchor.constraint(equalTo: pathBar.topAnchor),
            pathBar.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            pathBar.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            pathBar.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            message.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            message.centerYAnchor.constraint(equalTo: view.safeAreaLayoutGuide.centerYAnchor, constant: -16),
            message.widthAnchor.constraint(lessThanOrEqualTo: view.widthAnchor, constant: -40),
        ])
    }

    func show(message content: MessageView.Content?) {
        // Loaded first, as this may be called before the window is shown.
        loadViewIfNeeded()
        files.view.isHidden = content != nil
        message.show(content)
    }
}

/// Says why there are no files to see, and what can be done about it.
final class MessageView: NSStackView {
    struct Content: Equatable {
        var symbol: String?
        var title: String
        var detail = ""
        var action: String?

        static func welcome(hasServers: Bool) -> Content {
            hasServers
                ? Content(
                    symbol: "server.rack", title: String(localized: "No Server Selected"),
                    action: String(localized: "Connect to Server…"))
                : Content(
                    symbol: "server.rack", title: String(localized: "Welcome to Starport"),
                    action: String(localized: "Connect to Server…"))
        }

        static func loading(_ title: String) -> Content {
            Content(title: title, action: String(localized: "Cancel"))
        }

        static let searching = Content(title: String(localized: "Searching…"), action: String(localized: "Stop"))

        static func noResults(isComplete: Bool) -> Content {
            Content(
                symbol: "magnifyingglass", title: String(localized: "No Results Found"),
                detail: isComplete ? String(localized: "This folder and all folders in it were searched.") : "")
        }

        static func failure(_ error: any Error, server: SavedServer?) -> Content {
            Content(
                symbol: failureSymbol(error), title: failureTitle(error, server: server),
                detail: error.isCancellation ? "" : error.localizedDescription,
                action: String(localized: "Try Again"))
        }
    }

    var onAction: () -> Void = {}
    /// Most folders open at once. Flashing a message in between only makes it feel slower.
    var delaysLoading = true
    private let icon = NSImageView()
    private let spinner = NSProgressIndicator()
    private let title = NSTextField(labelWithString: "")
    private let detail = NSTextField(wrappingLabelWithString: "")
    private let button = NSButton(title: "", target: nil, action: nil)
    private var reveal: Task<Void, Never>?

    init() {
        super.init(frame: .zero)
        orientation = .vertical
        spacing = 10
        icon.symbolConfiguration = .init(pointSize: 36, weight: .light)
        icon.contentTintColor = .tertiaryLabelColor
        spinner.style = .spinning
        spinner.controlSize = .small
        title.font = .systemFont(ofSize: 15, weight: .semibold)
        title.lineBreakMode = .byTruncatingMiddle
        detail.textColor = .secondaryLabelColor
        detail.alignment = .center
        detail.isSelectable = true
        detail.widthAnchor.constraint(lessThanOrEqualToConstant: 440).isActive = true
        button.bezelStyle = .push
        button.target = self
        button.action = #selector(pressed)
        for part in [icon, spinner, title, detail, button] { addArrangedSubview(part) }
        setCustomSpacing(16, after: detail)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    @objc private func pressed() { onAction() }

    func show(_ content: Content?) {
        reveal?.cancel()
        guard let content else {
            isHidden = true
            spinner.stopAnimation(nil)
            return
        }
        let isLoading = content.symbol == nil
        if isLoading, delaysLoading, isHidden || title.stringValue != content.title {
            isHidden = true
            reveal = Task {
                try? await Task.sleep(for: .milliseconds(300))
                if !Task.isCancelled { isHidden = false }
            }
        } else {
            isHidden = false
        }
        icon.isHidden = isLoading
        icon.image = content.symbol.flatMap { NSImage(systemSymbolName: $0, accessibilityDescription: nil) }
        spinner.isHidden = !isLoading
        if isLoading { spinner.startAnimation(nil) } else { spinner.stopAnimation(nil) }
        title.stringValue = content.title
        detail.stringValue = content.detail
        // Lists of failed login attempts are easier to read lined up.
        detail.alignment = content.detail.contains("\n") ? .left : .center
        detail.isHidden = content.detail.isEmpty
        button.title = content.action ?? ""
        button.isHidden = content.action == nil
    }
}

/// Says what is missing from the files above it, and what can be done about it. Takes up no room otherwise.
final class WarningBar: NSView {
    var onAction: () -> Void = {}
    private let label = NSTextField(labelWithString: "")
    private let button = NSButton(title: "", target: nil, action: nil)
    private var height: NSLayoutConstraint?

    init() {
        super.init(frame: .zero)
        isHidden = true
        let line = NSBox()
        line.boxType = .separator
        let icon = NSImageView(
            image: NSImage(systemSymbolName: "exclamationmark.triangle", accessibilityDescription: nil) ?? NSImage())
        icon.contentTintColor = .secondaryLabelColor
        icon.setContentHuggingPriority(.required, for: .horizontal)
        label.lineBreakMode = .byTruncatingTail
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        button.bezelStyle = .push
        button.controlSize = .small
        button.target = self
        button.action = #selector(pressed)
        button.setContentCompressionResistancePriority(.required, for: .horizontal)
        for part in [line, icon, label, button] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        let height = heightAnchor.constraint(equalToConstant: 0)
        self.height = height
        NSLayoutConstraint.activate([
            height,
            line.topAnchor.constraint(equalTo: topAnchor),
            line.leadingAnchor.constraint(equalTo: leadingAnchor),
            line.trailingAnchor.constraint(equalTo: trailingAnchor),
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 14),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            label.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
            label.trailingAnchor.constraint(lessThanOrEqualTo: button.leadingAnchor, constant: -10),
            button.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -14),
            button.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    @objc private func pressed() { onAction() }

    func show(_ text: String?, action: String? = nil) {
        isHidden = text == nil
        height?.constant = text == nil ? 0 : 34
        label.stringValue = text ?? ""
        label.toolTip = text
        button.title = action ?? ""
        button.isHidden = action == nil
    }
}

/// Where the folder is, and how much is in it.
final class PathBar: NSView {
    var onOpen: (RemotePath) -> Void = { _ in }
    private let path = NSPathControl()
    private let label = NSTextField(labelWithString: "")
    private let spinner = NSProgressIndicator()
    private var folders: [RemotePath] = []

    var status: String {
        get { label.stringValue }
        set { label.stringValue = newValue }
    }

    /// Appears only after a moment, as most things are done by then.
    var isBusy = false {
        didSet {
            guard isBusy != oldValue else { return }
            reveal?.cancel()
            if isBusy {
                reveal = Task {
                    try? await Task.sleep(for: .milliseconds(300))
                    if !Task.isCancelled { spinner.startAnimation(nil) }
                }
            } else {
                spinner.stopAnimation(nil)
            }
        }
    }
    private var reveal: Task<Void, Never>?

    init() {
        super.init(frame: .zero)
        let line = NSBox()
        line.boxType = .separator
        path.pathStyle = .standard
        path.isEditable = false
        path.controlSize = .small
        path.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        path.target = self
        path.action = #selector(clicked)
        path.setAccessibilityLabel(String(localized: "Path"))
        path.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        path.setContentHuggingPriority(.defaultLow, for: .horizontal)
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        label.textColor = .secondaryLabelColor
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false
        for part in [line, path, label, spinner] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: 28),
            line.topAnchor.constraint(equalTo: topAnchor),
            line.leadingAnchor.constraint(equalTo: leadingAnchor),
            line.trailingAnchor.constraint(equalTo: trailingAnchor),
            path.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            path.centerYAnchor.constraint(equalTo: centerYAnchor),
            path.trailingAnchor.constraint(lessThanOrEqualTo: spinner.leadingAnchor, constant: -10),
            spinner.trailingAnchor.constraint(equalTo: label.leadingAnchor, constant: -8),
            spinner.centerYAnchor.constraint(equalTo: centerYAnchor),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -14),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func show(_ folder: RemotePath?, on server: SavedServer?) {
        isHidden = folder == nil
        folders = folder?.ancestry ?? []
        path.pathItems = folders.map { folder in
            let item = NSPathControlItem()
            (item.title, item.image) = Self.label(for: folder, on: server, size: 14)
            return item
        }
    }

    /// What to call a folder where the ones it is in are shown as well. The outermost goes by the
    /// name of the server.
    static func label(for folder: RemotePath, on server: SavedServer?, size: CGFloat) -> (String, NSImage?) {
        let isRoot = folder == .root
        let icon = (isRoot ? serverIcon : FileKinds.folderIcon)?.copy() as? NSImage
        icon?.size = NSSize(width: size, height: size)
        return (isRoot ? server?.title ?? "/" : folder.displayName, icon)
    }

    /// Path controls stretch symbols to a square, so this one is drawn into a square.
    private static let serverIcon: NSImage? = {
        let symbol = NSImage(systemSymbolName: "server.rack", accessibilityDescription: nil)?
            .withSymbolConfiguration(.init(pointSize: 11, weight: .regular))
        guard let symbol else { return nil }
        let icon = NSImage(size: NSSize(width: 14, height: 14), flipped: false) { bounds in
            let scale = min(1, bounds.width / symbol.size.width, bounds.height / symbol.size.height)
            let size = NSSize(width: symbol.size.width * scale, height: symbol.size.height * scale)
            symbol.draw(in: NSRect(
                x: bounds.midX - size.width / 2, y: bounds.midY - size.height / 2,
                width: size.width, height: size.height))
            return true
        }
        icon.isTemplate = true
        return icon
    }()

    @objc private func clicked() {
        guard let item = path.clickedPathItem, let index = path.pathItems.firstIndex(of: item) else { return }
        onOpen(folders[index])
    }
}
