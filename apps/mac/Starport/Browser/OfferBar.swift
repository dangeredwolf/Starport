import AppKit

/// Below the toolbar while there are files from elsewhere that still need a place on a server.
final class OfferBar: NSTitlebarAccessoryViewController {
    let files: [URL]
    /// Temporary files that belong to this offer until accepted (and handed to the transfer) or declined.
    let baggage: [Staging]
    let accept = NSButton(title: String(localized: "Upload Here"), target: nil, action: nil)
    let decline = NSButton(title: String(localized: "Cancel"), target: nil, action: nil)
    private let label = NSTextField(labelWithString: "")

    init(_ files: [URL], baggage: [Staging] = []) {
        self.files = files
        self.baggage = baggage
        super.init(nibName: nil, bundle: nil)
        layoutAttribute = .bottom
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private var summary: String { Words.nameOrCount(files.map(\.lastPathComponent)) }

    override func loadView() {
        let icon = NSImageView(
            image: files.count == 1
                ? NSWorkspace.shared.icon(forFile: files[0].path)
                : NSImage(systemSymbolName: "doc.on.doc", accessibilityDescription: nil) ?? NSImage())
        icon.setContentHuggingPriority(.required, for: .horizontal)
        label.lineBreakMode = .byTruncatingMiddle
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        label.setContentHuggingPriority(.defaultLow, for: .horizontal)
        for button in [accept, decline] {
            button.bezelStyle = .push
            button.controlSize = .regular
            button.setContentCompressionResistancePriority(.required, for: .horizontal)
        }
        accept.bezelColor = .controlAccentColor
        let row = NSStackView(views: [icon, label, decline, accept])
        row.spacing = 8
        row.edgeInsets = NSEdgeInsets(top: 6, left: 14, bottom: 6, right: 14)
        NSLayoutConstraint.activate([
            icon.widthAnchor.constraint(equalToConstant: 18), icon.heightAnchor.constraint(equalToConstant: 18),
            row.heightAnchor.constraint(equalToConstant: 38),
        ])
        view = row
        show(folder: nil)
    }

    /// The folder that is open, if files can be put there.
    func show(folder: String?) {
        loadViewIfNeeded()
        label.stringValue =
            if let folder {
                String(localized: "Upload \(summary) to “\(folder)”?")
            } else if files.count == 1 {
                String(localized: "To upload \(summary), open the folder where it should go.")
            } else {
                String(localized: "To upload \(summary), open the folder where they should go.")
            }
        accept.isEnabled = folder != nil
    }
}
