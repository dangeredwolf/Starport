import AppKit
import StarportCore

struct Activity {
    struct Action {
        let symbol: String
        let label: String
        let run: () -> Void
    }

    let symbol: String
    let title: String
    let detail: String
    let isProblem: Bool
    /// From 0 to 1. `nil` when nothing is going on.
    let progress: Double?
    let actions: [Action]
    /// What there is in the menu, in groups.
    var menu: [[Action]] = []

    init(_ sync: FolderSync, restore: @escaping () -> Void) {
        let running = sync.stage == .working
        symbol = "arrow.triangle.2.circlepath"
        title = "\(sync.place.folder.displayName) · \(sync.sideNames.joined(separator: " ↔ "))"
        if running {
            detail = sync.detail
        } else {
            detail = sync.detail.isEmpty ? sync.title : Words.row(sync.title, sync.detail)
        }
        isProblem = sync.outcome == .incomplete || sync.outcome == .failure
        progress = running ? (sync.fraction ?? 0) : nil
        let show = Action(symbol: "arrow.up.right.square", label: String(localized: "Show Synchronization"), run: restore)
        actions = running ? [show, .stop { sync.stop() }] : [show]
        menu = [actions]
    }

    init(_ transfer: Transfer, in center: TransferCenter) {
        let status = TransferStatus(transfer)
        title = status.title
        detail = status.detail
        symbol = transfer.direction.symbol
        guard transfer.isOver else {
            isProblem = false
            progress = transfer.progress.fraction ?? 0
            var actions: [Action] = []
            if transfer.canPause {
                actions.append(Action(symbol: "pause.circle.fill", label: String(localized: "Pause")) { transfer.pause() })
            }
            if transfer.canResume {
                actions.append(
                    Action(symbol: "play.circle.fill", label: String(localized: "Resume")) { [weak center] in
                        center?.retry(transfer)
                    })
            }
            actions.append(.stop { transfer.cancel() })
            self.actions = actions
            menu = [actions, Self.order(of: transfer, in: center)]
            return
        }
        isProblem = !transfer.problems.isEmpty
        progress = nil
        var actions: [Action] = []
        if isProblem {
            actions.append(
                Action(
                    symbol: "info.circle.fill", label: String(localized: "Show Problems")
                ) { Self.showProblems(of: transfer) })
        }
        if transfer.canRetry { actions.append(.tryAgain { [weak center] in center?.retry(transfer) }) }
        if transfer.connection?.canElevate == true, !transfer.denied.isEmpty {
            actions.append(Action(symbol: "shield", label: String(localized: "Enter Sudo Mode")) {
                BrowserWindowController.redoWithSudo(transfer)
            })
        }
        let files = transfer.savedFiles
        if !files.isEmpty {
            actions.append(
                Action(symbol: "magnifyingglass.circle.fill", label: String(localized: "Show in Finder")) {
                    NSWorkspace.shared.activateFileViewerSelecting(files)
                })
        }
        self.actions = actions
        let remove = Action(symbol: "minus.circle", label: String(localized: "Remove from List")) { [weak center] in
            center?.remove(transfer)
        }
        menu = [actions, [remove]]
    }

    /// What changes when it begins.
    private static func order(of transfer: Transfer, in center: TransferCenter) -> [Action] {
        var actions: [Action] = []
        if transfer.canBeMoved {
            let isFirst = transfer.isPrioritized
            actions.append(
                Action(
                    symbol: isFirst ? "arrow.down.to.line" : "arrow.up.to.line",
                    label: isFirst ? String(localized: "Don't Transfer First") : String(localized: "Transfer First")
                ) { [weak center] in center?.prioritize(transfer, !isFirst) })
        }
        if center.canShift(transfer, up: true) {
            actions.append(Action(symbol: "arrow.up", label: String(localized: "Move Up")) { [weak center] in
                center?.shift(transfer, up: true)
            })
        }
        if center.canShift(transfer, up: false) {
            actions.append(Action(symbol: "arrow.down", label: String(localized: "Move Down")) { [weak center] in
                center?.shift(transfer, up: false)
            })
        }
        return actions
    }

    init(_ edit: Edit) {
        let status = EditStatus(edit)
        title = status.title
        detail = status.detail
        symbol = edit.needsAttention ? "exclamationmark.circle" : "pencil.circle"
        isProblem = edit.needsAttention && edit.job == nil
        progress = edit.job.map { $0.totals().progress.fraction ?? 0 }
        if edit.job != nil {
            actions = [.stop { edit.stop() }]
        } else if edit.needsDecision {
            actions = [Action(symbol: "questionmark.circle.fill", label: String(localized: "Resolve…")) { edit.ask() }]
        } else if edit.needsAttention {
            actions = [.tryAgain { edit.tryAgain() }]
        } else {
            actions = []
        }
    }

    init(_ status: DriveStatus) {
        title = status.title
        detail = status.detail
        isProblem = status.isProblem
        symbol = status.isProblem ? "exclamationmark.circle" : "externaldrive.connected.to.line.below"
        progress = status.totals.map { overallProgress(all: [$0]).fraction ?? 0 }
        actions = switch status.subject {
        case .stuck: [Action(symbol: "questionmark.circle.fill", label: String(localized: "Resolve…")) { status.ask() }]
        case .failure: [.tryAgain { status.drive.tryAgain(evenStuck: true) }]
        case .uploads, .keptBoth, .leftBehind: []
        }
    }

    private static func showProblems(of transfer: Transfer) {
        let alert = NSAlert()
        alert.messageText = TransferStatus(transfer).title
        let text = NSTextView(frame: NSRect(x: 0, y: 0, width: 420, height: 160))
        text.string = transfer.problems.joined(separator: "\n")
        text.isEditable = false
        text.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        text.autoresizingMask = .width
        let scroll = NSScrollView(frame: text.frame)
        scroll.documentView = text
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        alert.accessoryView = scroll
        if let window = BrowserWindowController.window(for: transfer.connection) {
            alert.beginSheetModal(for: window)
        } else {
            alert.runModal()
        }
    }
}

private extension Activity.Action {
    static func stop(_ run: @escaping () -> Void) -> Self {
        Self(symbol: "xmark.circle.fill", label: String(localized: "Stop"), run: run)
    }

    static func tryAgain(_ run: @escaping () -> Void) -> Self {
        Self(symbol: "arrow.clockwise.circle.fill", label: String(localized: "Try Again"), run: run)
    }
}

/// What a row shows below everything else, if the user wants to know more.
struct ActivityDetails {
    static let lineHeight: CGFloat = 17
    private static let margin: CGFloat = 8

    let lines: [(text: String, isProblem: Bool)]
    var height: CGFloat { CGFloat(lines.count) * Self.lineHeight + Self.margin }

    init(_ transfer: Transfer) {
        lines = [(transfer.route, false)]
    }

    init(_ transfer: Transfer, _ contents: TransferParts) {
        var lines = [(text: transfer.route, isProblem: false)]
        lines += contents.parts.map { (Words.row($0.name, $0.detail), $0.isProblem) }
        if contents.others > 0 { lines.append((String(localized: "\(contents.others) more items"), false)) }
        self.lines = lines
    }
}

final class ActivityRow: NSTableCellView {
    static let height: CGFloat = 62

    private let icon = NSImageView()
    private let title = NSTextField(labelWithString: "")
    private let detail = NSTextField(labelWithString: "")
    private let bar = NSProgressIndicator()
    private let buttons = NSStackView()
    private let details = NSStackView()
    private var actions: [Activity.Action] = []

    init() {
        super.init(frame: .zero)
        title.lineBreakMode = .byTruncatingMiddle
        detail.font = .monospacedDigitSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
        detail.lineBreakMode = .byTruncatingMiddle
        bar.style = .bar
        bar.controlSize = .small
        bar.maxValue = 1
        // Left empty until the size is known. Once the animation for that has run, macOS 27 goes on
        // showing it instead of the value.
        bar.isIndeterminate = false
        buttons.spacing = 6
        details.orientation = .vertical
        details.alignment = .leading
        details.spacing = 0
        // What is always there, with the details below it.
        let main = NSView()
        main.translatesAutoresizingMaskIntoConstraints = false
        addSubview(main)
        for part in [icon, title, detail, bar, buttons] {
            part.translatesAutoresizingMaskIntoConstraints = false
            main.addSubview(part)
        }
        details.translatesAutoresizingMaskIntoConstraints = false
        addSubview(details)
        buttons.setHuggingPriority(.required, for: .horizontal)
        for label in [title, detail] {
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        NSLayoutConstraint.activate([
            main.topAnchor.constraint(equalTo: topAnchor),
            main.leadingAnchor.constraint(equalTo: leadingAnchor),
            main.trailingAnchor.constraint(equalTo: trailingAnchor),
            main.heightAnchor.constraint(equalToConstant: Self.height),
            details.topAnchor.constraint(equalTo: main.bottomAnchor),
            details.leadingAnchor.constraint(equalTo: title.leadingAnchor),
            details.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -8),
            icon.leadingAnchor.constraint(equalTo: main.leadingAnchor, constant: 8),
            icon.centerYAnchor.constraint(equalTo: main.centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 24),
            title.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 10),
            title.trailingAnchor.constraint(equalTo: buttons.leadingAnchor, constant: -8),
            title.topAnchor.constraint(equalTo: main.topAnchor, constant: 8),
            bar.leadingAnchor.constraint(equalTo: title.leadingAnchor),
            bar.trailingAnchor.constraint(equalTo: title.trailingAnchor),
            bar.centerYAnchor.constraint(equalTo: main.centerYAnchor, constant: 2),
            detail.leadingAnchor.constraint(equalTo: title.leadingAnchor),
            detail.trailingAnchor.constraint(equalTo: title.trailingAnchor),
            detail.bottomAnchor.constraint(equalTo: main.bottomAnchor, constant: -8),
            buttons.trailingAnchor.constraint(equalTo: main.trailingAnchor, constant: -8),
            buttons.centerYAnchor.constraint(equalTo: main.centerYAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// `more` opens and closes the details.
    func show(_ activity: Activity, details shown: ActivityDetails? = nil, more: Activity.Action? = nil) {
        show(shown)
        title.stringValue = activity.title
        title.toolTip = activity.title
        detail.stringValue = activity.detail
        detail.toolTip = activity.detail
        detail.textColor = activity.isProblem ? .systemRed : .secondaryLabelColor
        icon.image = NSImage(systemSymbolName: activity.symbol, accessibilityDescription: nil)?
            .withSymbolConfiguration(.init(pointSize: 20, weight: .regular))
        bar.isHidden = activity.progress == nil
        bar.doubleValue = activity.progress ?? 0
        let old = actions.map(\.label)
        actions = activity.actions + (more.map { [$0] } ?? [])
        // This happens several times per second. A button that is just being clicked has to stay.
        guard actions.map(\.label) != old else { return }
        buttons.arrangedSubviews.forEach { $0.removeFromSuperview() }
        for (index, action) in actions.enumerated() {
            let image = NSImage(systemSymbolName: action.symbol, accessibilityDescription: action.label)!
            let button = NSButton(image: image, target: self, action: #selector(run))
            button.tag = index
            button.isBordered = false
            button.contentTintColor = .secondaryLabelColor
            button.toolTip = action.label
            // Otherwise buttons take up what the text could use.
            button.setContentHuggingPriority(.required, for: .horizontal)
            buttons.addArrangedSubview(button)
        }
    }

    private func show(_ shown: ActivityDetails?) {
        let lines = shown?.lines ?? []
        while details.arrangedSubviews.count > lines.count { details.arrangedSubviews.last?.removeFromSuperview() }
        while details.arrangedSubviews.count < lines.count {
            let label = NSTextField(labelWithString: "")
            label.font = .monospacedDigitSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
            label.lineBreakMode = .byTruncatingMiddle
            label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            label.heightAnchor.constraint(equalToConstant: ActivityDetails.lineHeight).isActive = true
            details.addArrangedSubview(label)
        }
        for (view, line) in zip(details.arrangedSubviews, lines) {
            guard let label = view as? NSTextField else { continue }
            label.stringValue = line.text
            label.toolTip = line.text
            label.textColor = line.isProblem ? .systemRed : .secondaryLabelColor
        }
    }

    @objc private func run(_ sender: NSButton) {
        if actions.indices.contains(sender.tag) { actions[sender.tag].run() }
    }
}
