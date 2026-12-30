import QuickLook
import StarportCore
import UIKit
import UniformTypeIdentifiers

/// Shows anything that iOS can show. Notes and signatures that are added to it are saved to the server.
final class FileViewerController: QLPreviewController, QLPreviewControllerDataSource, QLPreviewControllerDelegate {
    private let remote: RemoteFile
    /// To ask on top of, should this be closed before everything is saved.
    private weak var host: UIViewController?
    private weak var window: UIWindow?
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
        remote.editor = viewer
        viewer.window = controller.viewIfLoaded?.window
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
        // Save even a second edit made during an upload before the app can be suspended.
        do { try remote.annotations.keepAnnotations(remote) }
        catch { NSLog("Cannot keep annotations: %@", "\(error)") }
        guard remote.savingAnnotations == nil else { return }
        remote.savingAnnotations = Task {
            while hasMore {
                hasMore = false
                let path = remote.path
                guard await upload() else { break }
                if hasMore {
                    // Keep Both may have moved the file. Update the draft's base version too.
                    do { try remote.annotations.keepAnnotations(remote) }
                    catch { NSLog("Cannot update annotations: %@", "\(error)"); continue }
                    if remote.path == path { continue }
                }
                try? remote.annotations.removeAnnotations(for: path, on: remote.server)
            }
            remote.savingAnnotations = nil
        }
    }

    private var stage: UIViewController? {
        if viewIfLoaded?.window != nil, !isBeingDismissed { return self }
        if let host, host.viewIfLoaded?.window != nil { return host }
        return window?.rootViewController?.topmost
    }

    private func upload() async -> Bool {
        while let stage {
            do {
                return try await stage.save(remote) { try await remote.store() }
            } catch {
                let question = Question(
                    symbol: "exclamationmark.icloud", isWarning: true,
                    title: String(localized: "Couldn't save “\(remote.name)”"),
                    message: error.localizedDescription, choices: [.init(title: String(localized: "Try Again"))],
                    wayOut: String(localized: "Close"))
                guard await self.stage?.ask(question)?.choice != nil else { return false }
            }
        }
        return false
    }

    /// A missing presenter or a cancelled conflict leaves the draft available on the next open.
    static func recover(_ remote: RemoteFile, from host: UIViewController) async throws -> Bool {
        let path = remote.path
        guard let draft = try remote.annotations.annotation(for: path, on: remote.server) else { return true }
        let question = Question(
            symbol: "pencil.and.scribble", title: String(localized: "Unsaved changes"),
            message: String(localized: "Your annotations on “\(remote.name)” haven’t uploaded."),
            choices: [
                .init(title: String(localized: "Save")),
                .init(title: String(localized: "Discard Changes"), isDestructive: true),
            ], wayOut: String(localized: "Close"))
        switch await host.ask(question)?.choice {
        case 0:
            try remote.restore(draft)
            guard try await host.save(remote, { try await remote.store() }) else { return false }
        case 1: remote.resume(from: nil)
        default: return false
        }
        try remote.annotations.removeAnnotations(for: path, on: remote.server)
        return true
    }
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
