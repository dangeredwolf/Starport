import QuickLook
import StarportCore
import UIKit
import UniformTypeIdentifiers

/// Shows anything that iOS can show. Notes and signatures that are added to it are saved to the server.
final class FileViewerController: QLPreviewController, QLPreviewControllerDataSource, QLPreviewControllerDelegate {
    private let remote: RemoteFile
    /// To ask on top of, should this be closed before everything is saved.
    private weak var host: UIViewController?
    private var saving: Task<Void, Never>?
    private var hasMore = false

    init(_ remote: RemoteFile) {
        self.remote = remote
        super.init(nibName: nil, bundle: nil)
        dataSource = self
        delegate = self
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    static func present(_ remote: RemoteFile, from controller: UIViewController) {
        let viewer = FileViewerController(remote)
        viewer.host = controller
        controller.topmost.present(viewer, animated: true)
    }

    func numberOfPreviewItems(in controller: QLPreviewController) -> Int { 1 }

    func previewController(_ controller: QLPreviewController, previewItemAt index: Int) -> any QLPreviewItem {
        remote.local as NSURL
    }

    func previewController(
        _ controller: QLPreviewController, editingModeFor previewItem: any QLPreviewItem
    ) -> QLPreviewItemEditingMode { .updateContents }

    func previewController(_ controller: QLPreviewController, didUpdateContentsOf previewItem: any QLPreviewItem) {
        hasMore = true
        guard saving == nil else { return }
        saving = Task {
            // More may come while this is being uploaded.
            while hasMore {
                hasMore = false
                await upload()
            }
            saving = nil
        }
    }

    private var stage: UIViewController? { viewIfLoaded?.window == nil ? host : self }

    private func upload() async {
        guard let stage else { return }
        while true {
            do {
                if try await !stage.save(remote, { try await remote.store() }) { discard() }
                return
            } catch {
                let question = Question(
                    symbol: "exclamationmark.icloud", isWarning: true,
                title: String(localized: "Couldn't save “\(remote.name)”"),
                    message: error.localizedDescription, choices: [.init(title: String(localized: "Try Again"))],
                    wayOut: String(localized: "Discard Changes"))
                guard await self.stage?.ask(question)?.choice != nil else { return discard() }
            }
        }
    }

    /// Next time, it is downloaded again.
    private func discard() { remote.resume(from: nil) }
}

enum FileOpening {
    /// Whether to show a file even though it could be edited as text, as there is more to it.
    static func isBetterShown(_ name: String) -> Bool {
        guard let type = UTType(filenameExtension: (name as NSString).pathExtension) else { return false }
        let shown: [UTType] = [
            .image, .pdf, .rtf, .delimitedText, .vCard, .calendarEvent, .threeDContent, .x509Certificate,
        ]
        return shown.contains(where: type.conforms)
    }
}
