import AppKit
import Quartz
import StarportCore

/// Shows what is selected in a window in the Quick Look panel. There is only one panel, which turns
/// to the window in front by itself.
final class QuickLook: NSObject {
    /// Files that are only passed on the way to another are not worth starting a download for, as
    /// stopping it costs a connection.
    static var pause = Duration.milliseconds(200)

    private let files: FileListViewController
    private let cache: PreviewCache
    /// Set while the panel shows files of this window.
    private var panel: QLPreviewPanel?
    private var previews: [FilePreview] = []
    private(set) var current: FilePreview?
    private var observation: NSKeyValueObservation?
    private var update: Task<Void, Never>?
    private var load: Task<Void, Never>?
    private var loadingSince = ContinuousClock.now
    let message = PreviewMessage()
    private lazy var heartbeat = Heartbeat("Downloading a preview") { [weak self] in self?.updateMessage() }

    init(files: FileListViewController, cache: PreviewCache) {
        self.files = files
        self.cache = cache
        super.init()
        message.onAction = { [weak self] in self?.loadAnyway() }
    }

    // MARK: The panel

    static var isOpen: Bool {
        QLPreviewPanel.sharedPreviewPanelExists() && QLPreviewPanel.shared().isVisible
    }

    func toggle() {
        let isShown = files.targets == files.selection
        if Self.isOpen, isShown {
            QLPreviewPanel.shared().orderOut(nil)
            return
        }
        // The panel follows the selection, which a click with the right mouse button leaves alone.
        if !isShown { files.selectTargets() }
        guard !files.selection.isEmpty else { return }
        // It then looks for a window that has something to show.
        QLPreviewPanel.shared().makeKeyAndOrderFront(nil)
    }

    func begin(_ panel: QLPreviewPanel) {
        self.panel = panel
        panel.dataSource = self
        panel.delegate = self
        show(files.selection, isFirst: true)
        observation = panel.observe(\.currentPreviewItemIndex) { [weak self] _, _ in
            MainActor.assumeIsolated { self?.turnToCurrent() }
        }
    }

    func end() {
        guard let panel else { return }
        observation = nil
        update?.cancel()
        update = nil
        self.panel = nil
        previews = []
        turn(to: nil)
        message.removeFromSuperview()
        // It does not hold on to them.
        panel.dataSource = nil
        panel.delegate = nil
    }

    func close() {
        if panel != nil, Self.isOpen { QLPreviewPanel.shared().orderOut(nil) }
        end()
    }

    // MARK: What it shows

    /// Call when the selection may have changed.
    func selectionChanged() {
        guard panel != nil, update == nil else { return }
        // While the list is updated, the selection comes and goes.
        update = Task {
            await Task.yield()
            guard !Task.isCancelled else { return }
            update = nil
            show(files.selection)
        }
    }

    private func show(_ nodes: [FileNode], isFirst: Bool = false) {
        guard let panel, let connection = files.connection else {
            if !previews.isEmpty {
                previews = []
                self.panel?.reloadData()
                turn(to: nil)
            }
            return
        }
        // Those that stay keep what they have downloaded.
        let old = Dictionary(previews.map { ($0.key, $0) }) { first, _ in first }
        let new = nodes.map { node in
            let preview = FilePreview(of: node.path, node.item, on: connection)
            return old[preview.key] ?? preview
        }
        guard new != previews || isFirst else { return }
        previews = new
        panel.reloadData()
        turnToCurrent(isFirst: isFirst)
    }

    private func turnToCurrent(isFirst: Bool = false) {
        guard let panel else { return }
        let index = panel.currentPreviewItemIndex
        turn(to: previews.indices.contains(index) ? previews[index] : previews.first, isFirst: isFirst)
    }

    private func turn(to preview: FilePreview?, isFirst: Bool = false) {
        guard preview !== current else { return }
        if let load {
            load.cancel()
            current?.startOver()
        }
        load = nil
        heartbeat.isRunning = false
        current = preview
        if let preview {
            preview.look(in: cache, limit: Preferences.previewLimit)
            switch preview.state {
            case .waiting: start(preview, limit: Preferences.previewLimit, after: isFirst ? .zero : Self.pause)
            case .ready: panel?.refreshCurrentPreviewItem()
            default: break
            }
        }
        updateMessage()
    }

    private func start(_ preview: FilePreview, limit: UInt64?, after pause: Duration = .zero) {
        loadingSince = .now
        heartbeat.isRunning = true
        load = Task {
            if pause > .zero { try? await Task.sleep(for: pause) }
            guard !Task.isCancelled else { return }
            await preview.load(into: cache, limit: limit)
            // Otherwise somebody else has taken over.
            guard !Task.isCancelled else { return }
            load = nil
            heartbeat.isRunning = false
            panel?.refreshCurrentPreviewItem()
            updateMessage()
        }
    }

    /// The user knows how large it is, or wants to give it another try.
    private func loadAnyway() {
        guard let current else { return }
        let limit: UInt64?
        switch current.state {
        case .tooLarge: limit = nil
        case .failed: limit = Preferences.previewLimit
        case .waiting, .loading, .ready, .unavailable: return
        }
        current.startOver()
        start(current, limit: limit)
        updateMessage()
    }

    private func updateMessage() {
        guard let panel, let current, let content = content(for: current) else {
            message.show(nil)
            return
        }
        if message.superview == nil { message.cover(panel) }
        message.show(content)
    }

    /// What to say where the file would be.
    private func content(for preview: FilePreview) -> MessageView.Content? {
        let item = preview.item
        switch preview.state {
        case .ready, .waiting: return nil
        case .loading(let job):
            // The panel shows a spinner of its own, which will do for short waits.
            guard .now - loadingSince > .seconds(1) else { return nil }
            return MessageView.Content(title: String(localized: "Downloading…"), detail: job.totals().progress.text)
        case .tooLarge:
            let limit = Self.text(Preferences.previewLimit)
            // Links do not say how large the file is that they lead to.
            let size = item.kind == .file ? item.size.map(Self.text) : nil
            return MessageView.Content(
                symbol: "arrow.down.circle",
                title: size.map { String(localized: "This File Is \($0)") }
                    ?? String(localized: "This File Is Larger Than \(limit)"),
                action: String(localized: "Download and Preview"))
        case .unavailable:
            return MessageView.Content(
                symbol: item.kind == .other ? "doc" : "folder", title: item.name, detail: FileKinds.description(of: item))
        case .failed(let error):
            return MessageView.Content(
                symbol: "exclamationmark.triangle", title: String(localized: "Couldn't Download This File"),
                detail: withoutPath(message: error.localizedDescription, name: item.name),
                action: String(localized: "Try Again"))
        }
    }

    private static func text(_ size: UInt64) -> String {
        Int64(clamping: size).formatted(.byteCount(style: .file))
    }
}

extension QuickLook: QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int { previews.count }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
        previews.indices.contains(index) ? previews[index] : nil
    }

    /// The arrow keys go on to other files, as if the list still had the focus.
    func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
        let keys: [NSEvent.SpecialKey] = [
            .upArrow, .downArrow, .leftArrow, .rightArrow, .pageUp, .pageDown, .home, .end,
        ]
        guard event.type == .keyDown, let key = event.specialKey, keys.contains(key) else { return false }
        files.outline.keyDown(with: event)
        return true
    }

    /// Where the panel appears to come from.
    func previewPanel(_ panel: QLPreviewPanel!, sourceFrameOnScreenFor item: (any QLPreviewItem)!) -> NSRect {
        (item as? FilePreview).flatMap { files.iconFrameOnScreen(of: $0.key.path) } ?? .zero
    }

    func previewPanel(
        _ panel: QLPreviewPanel!, transitionImageFor item: (any QLPreviewItem)!,
        contentRect: UnsafeMutablePointer<NSRect>!
    ) -> Any! {
        (item as? FilePreview).map { FileKinds.icon(for: $0.item) }
    }
}

/// Lies over the content of the panel, which itself has no way to say why there is nothing to see.
final class PreviewMessage: NSView {
    private let box = NSBox()
    let content = MessageView()

    var onAction: () -> Void {
        get { content.onAction }
        set { content.onAction = newValue }
    }

    init() {
        super.init(frame: .zero)
        isHidden = true
        box.boxType = .custom
        box.borderWidth = 0
        box.cornerRadius = 12
        // Like the preview of a text file.
        box.fillColor = .textBackgroundColor
        content.delaysLoading = false
        for part in [box, content] {
            part.translatesAutoresizingMaskIntoConstraints = false
            addSubview(part)
        }
        NSLayoutConstraint.activate([
            box.topAnchor.constraint(equalTo: topAnchor),
            box.bottomAnchor.constraint(equalTo: bottomAnchor),
            box.leadingAnchor.constraint(equalTo: leadingAnchor),
            box.trailingAnchor.constraint(equalTo: trailingAnchor),
            content.centerXAnchor.constraint(equalTo: centerXAnchor),
            content.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        // The panel takes the shape of what it shows, and not that of this.
        let width = content.widthAnchor.constraint(lessThanOrEqualTo: widthAnchor, constant: -40)
        width.priority = .defaultHigh
        width.isActive = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// Leaves the title bar free.
    func cover(_ panel: NSPanel) {
        guard let view = panel.contentView else { return }
        frame = NSRect(x: 5, y: 5, width: view.bounds.width - 10, height: view.bounds.height - 43)
        autoresizingMask = [.width, .height]
        view.addSubview(self)
    }

    func show(_ content: MessageView.Content?) {
        isHidden = content == nil
        self.content.show(content)
    }
}
