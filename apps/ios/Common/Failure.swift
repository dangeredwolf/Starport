import StarportCore
import UIKit

struct Failure {
    var symbol: String
    var title: String
    var detail: String

    init(_ error: any Error, server: SavedServer?) {
        symbol = failureSymbol(error)
        title = failureTitle(error, server: server)
        detail = error.isCancellation ? "" : error.localizedDescription
        let kind = (error as? StarportError)?.kind
        // iOS keeps it to itself when it is the one that said no.
        if kind == .unreachable || kind == .timedOut, let server, Self.isLocal(server.host) {
            let hint = String(localized: """
                This looks like a server on your own network. Make sure that Starport is allowed to use it in \
                Settings > Privacy & Security > Local Network.
                """)
            detail += "\n\n" + hint
        }
    }

    static func isLocal(_ host: String) -> Bool {
        if host.hasSuffix(".local") || host.hasSuffix(".lan") || !host.contains(where: { $0 == "." || $0 == ":" }) {
            return true
        }
        let labels = host.split(separator: ".", omittingEmptySubsequences: false)
        let parts = labels.compactMap { UInt8($0) }
        guard labels.count == 4, parts.count == 4 else { return host.lowercased().hasPrefix("fe80:") || host.lowercased().hasPrefix("fd") && host.contains(":") }
        return parts[0] == 10 || (parts[0], parts[1]) == (192, 168) || (parts[0], parts[1]) == (169, 254)
            || parts[0] == 172 && (16...31).contains(parts[1])
    }
}

extension UIContentUnavailableConfiguration {
    static func failure(_ error: any Error, server: SavedServer?, retry: @escaping () -> Void) -> Self {
        let failure = Failure(error, server: server)
        var content = UIContentUnavailableConfiguration.empty()
        content.image = UIImage(systemName: failure.symbol)
        content.text = failure.title
        content.secondaryText = failure.detail
        // Lists of failed login attempts are easier to read lined up.
        if failure.detail.contains("\n•") { content.alignment = .natural }
        content.button = .borderedProminent()
        content.button.title = String(localized: "Try Again")
        content.buttonProperties.primaryAction = UIAction { _ in retry() }
        return content
    }

    static var emptyFolder: Self {
        var content = empty()
        content.image = UIImage(systemName: "folder")
        content.text = String(localized: "Empty Folder")
        return content
    }

    static func loading(_ title: String, cancel: @escaping () -> Void) -> Self {
        var content = UIContentUnavailableConfiguration.loading()
        content.text = title
        content.button = .plain()
        content.button.title = String(localized: "Cancel")
        content.buttonProperties.primaryAction = UIAction { _ in cancel() }
        return content
    }
}

extension UIViewController {
    /// The one that the user sees, whatever was put on top of this one.
    var topmost: UIViewController {
        var top = self
        while let next = top.presentedViewController, !next.isBeingDismissed { top = next }
        return top
    }

    func show(_ error: any Error, _ title: String) {
        guard !error.isCancellation else { return }
        let alert = UIAlertController(title: title, message: error.localizedDescription, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: String(localized: "OK"), style: .default))
        topmost.present(alert, animated: true)
    }
}
