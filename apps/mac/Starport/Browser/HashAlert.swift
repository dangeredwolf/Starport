import AppKit
import StarportCore

/// Calculates hashes of files, and shows them. Closing it ends the calculation.
final class HashAlert {
    private static let width: CGFloat = 420

    let alert = NSAlert()
    private let hashing: Hashing
    private let status = NSTextField(labelWithString: "")
    private let bar = NSProgressIndicator()
    private let progress: NSStackView
    private let scroll = NSTextView.scrollableTextView()
    private let origin = NSTextField(labelWithString: "")
    private lazy var heartbeat = Heartbeat("Calculating hashes") { [weak self] in self?.showProgress() }
    private var hashes: Hashes?
    private var failure: (any Error)?
    private var isOver = false

    /// There is a line for each file if there are several, which take more room.
    init(title: String, hashing: Hashing, isSingle: Bool) {
        self.hashing = hashing
        progress = NSStackView(views: [status, bar])
        alert.messageText = title
        alert.addButton(withTitle: String(localized: "Copy")).isEnabled = false
        alert.addButton(withTitle: String(localized: "Cancel"))

        progress.orientation = .vertical
        progress.alignment = .leading
        bar.minValue = 0
        bar.maxValue = 1
        bar.isIndeterminate = true
        bar.startAnimation(nil)
        origin.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        origin.textColor = .secondaryLabelColor
        let text = scroll.documentView as? NSTextView
        text?.isEditable = false
        text?.font = .monospacedSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
        scroll.borderType = .bezelBorder

        // The size stays the same, as an alert does not follow what is in it.
        let content = NSView(frame: NSRect(x: 0, y: 0, width: Self.width, height: isSingle ? 80 : 200))
        for part in [progress, scroll, origin] {
            part.translatesAutoresizingMaskIntoConstraints = false
            content.addSubview(part)
        }
        NSLayoutConstraint.activate([
            progress.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            progress.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            progress.centerYAnchor.constraint(equalTo: content.centerYAnchor),
            bar.widthAnchor.constraint(equalTo: progress.widthAnchor),
            scroll.topAnchor.constraint(equalTo: content.topAnchor),
            scroll.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            scroll.bottomAnchor.constraint(equalTo: origin.topAnchor, constant: -8),
            origin.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            origin.trailingAnchor.constraint(lessThanOrEqualTo: content.trailingAnchor),
            origin.bottomAnchor.constraint(equalTo: content.bottomAnchor),
        ])
        alert.accessoryView = content
        scroll.isHidden = true
        origin.isHidden = true
        showProgress()
    }

    func begin(in window: NSWindow, onFailure: @escaping (any Error) -> Void) {
        heartbeat.isRunning = true
        let task = Task {
            do {
                let hashes = try await hashing.calculate()
                heartbeat.isRunning = false
                show(hashes)
            } catch {
                heartbeat.isRunning = false
                guard !isOver else { return }
                failure = error
                window.endSheet(alert.window, returnCode: .cancel)
            }
        }
        alert.beginSheetModal(for: window) { [self] response in
            isOver = true
            task.cancel()
            heartbeat.isRunning = false
            if let failure {
                // Makes room for what says so.
                alert.window.orderOut(nil)
                if !failure.isCancellation { onFailure(failure) }
            } else if response == .alertFirstButtonReturn, let hashes {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(hashes.text, forType: .string)
            }
        }
    }

    private func showProgress() {
        let progress = hashing.progress()
        status.stringValue = progress.text
        guard let fraction = progress.fraction else { return }
        bar.isIndeterminate = false
        bar.doubleValue = fraction
    }

    private func show(_ hashes: Hashes) {
        self.hashes = hashes
        (scroll.documentView as? NSTextView)?.string = hashes.text
        origin.stringValue = hashes.origin
        progress.isHidden = true
        scroll.isHidden = false
        origin.isHidden = false
        alert.buttons[0].isEnabled = true
        alert.buttons[1].title = String(localized: "Close")
    }
}
