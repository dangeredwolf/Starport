import AppKit
import UniformTypeIdentifiers

/// Hands what is shared to the app. It has the servers and the connections, and windows to ask questions
/// in, which an extension could only do half as well.
final class ShareViewController: NSViewController {
    override func loadView() { view = NSView() }

    override func viewDidLoad() {
        super.viewDidLoad()
        preferredContentSize = .zero
        Task {
            do {
                try await handOver()
                extensionContext?.completeRequest(returningItems: nil)
            } catch {
                extensionContext?.cancelRequest(withError: error)
            }
        }
    }

    private func handOver() async throws {
        Staging.removeOldLeftovers(olderThan: 24 * 60 * 60)
        let providers = (extensionContext?.inputItems ?? []).compactMap { $0 as? NSExtensionItem }
            .flatMap { $0.attachments ?? [] }
        var files: [URL] = []
        var staged: [Staging] = []
        do {
            for provider in providers {
                let (url, staging) = try await file(from: provider)
                files.append(url)
                if let staging { staged.append(staging) }
            }
            guard !files.isEmpty else { throw CocoaError(.fileReadNoSuchFile) }
            // This is in Starport.app/Contents/PlugIns/StarportShare.appex.
            let app = (0..<3).reduce(Bundle.main.bundleURL) { url, _ in url.deletingLastPathComponent() }
            try await NSWorkspace.shared.open(files, withApplicationAt: app, configuration: .init())
        } catch {
            staged.forEach { $0.remove() }
            throw error
        }
    }

    private func file(from provider: NSItemProvider) async throws -> (URL, Staging?) {
        if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
            let url: URL = try await withCheckedThrowingContinuation { continuation in
                _ = provider.loadObject(ofClass: URL.self) { url, error in
                    continuation.resume(with: Result { try url ?? { throw error ?? CocoaError(.fileReadUnknown) }() })
                }
            }
            return (url, nil)
        }
        // Not a file yet, such as a picture from Photos.
        let staging = try Staging(lasting: true)
        return (try await staging.take(provider), staging)
    }
}
