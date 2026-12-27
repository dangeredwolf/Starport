import StarportCore
import UIKit

final class ShareViewController: UIViewController {
    private let dialogs = QuestionDialogs()
    private lazy var app = AppContext.standard(dialogs: dialogs)
    private let navigation = UINavigationController()

    override func viewDidLoad() {
        chooseLanguage()
        super.viewDidLoad()
        dialogs.host = { [weak self] in self }
        isModalInPresentation = true
        addChild(navigation)
        navigation.view.frame = view.bounds
        navigation.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(navigation.view)
        navigation.didMove(toParent: self)
        let servers = ServerPickerViewController(
            app.servers.servers, title: String(localized: "Upload to Server")
        ) { [weak self] in self?.choose($0) }
        servers.navigationItem.rightBarButtonItem = UIBarButtonItem(
            systemItem: .cancel, primaryAction: UIAction { [weak self] _ in self?.cancel() })
        navigation.viewControllers = [servers]
    }

    private var providers: [NSItemProvider] {
        (extensionContext?.inputItems ?? []).compactMap { $0 as? NSExtensionItem }.flatMap { $0.attachments ?? [] }
    }

    private func choose(_ server: SavedServer) {
        let purpose = FolderPickerViewController.Purpose(
            action: String(localized: "Upload Here"), onPick: { [weak self] in self?.upload(to: $0, on: $1) },
            onCancel: { [weak self] in self?.cancel() })
        let picker = FolderPickerViewController(app: app, server: server, folder: nil, purpose: purpose)
        navigation.pushViewController(picker, animated: true)
    }

    private func upload(to folder: RemotePath, on connection: Connection) {
        Task {
            do {
                let staging = try Staging()
                let providers = providers
                let files = try await waiting(String(localized: "Getting the files ready")) {
                    var files: [URL] = []
                    for provider in providers {
                        try Task.checkCancellation()
                        files.append(try await staging.take(provider))
                    }
                    return files
                }
                let transfer = app.transfers.upload(files, to: folder, on: connection)
                let title = String(localized: "Uploading \(Words.nameOrCount(files.map(\.lastPathComponent)))")
                try await waiting(title, totals: { transfer.progress.totals }) {
                    await withTaskCancellationHandler {
                        for item in transfer.items { await item.end() }
                    } onCancel: {
                        Task { @MainActor in transfer.cancel() }
                    }
                    try Task.checkCancellation()
                }
                staging.remove()
                if !transfer.problems.isEmpty { return report(transfer) }
                // Skipping everything is a way of changing one's mind.
                if transfer.items.contains(where: { $0.error == nil }) { finish() }
            } catch {
                show(error, String(localized: "Couldn't upload"))
            }
        }
    }

    private func report(_ transfer: Transfer) {
        let alert = UIAlertController(
            title: TransferStatus(transfer).title, message: transfer.problems.prefix(10).joined(separator: "\n\n"),
            preferredStyle: .alert)
        let isLost = transfer.hasFailed
        alert.addAction(
            UIAlertAction(
                title: String(localized: "OK"), style: .default
            ) { [weak self] _ in if !isLost { self?.finish() } })
        topmost.present(alert, animated: true)
    }

    private func finish() {
        app.connections.all.forEach(app.connections.close)
        extensionContext?.completeRequest(returningItems: nil)
    }

    private func cancel() {
        app.connections.all.forEach(app.connections.close)
        extensionContext?.cancelRequest(withError: CocoaError(.userCancelled))
    }
}
