import AppKit

/// Does something that takes a while, and says so in a sheet if it fails, unless it was only cancelled.
/// `failure` is what did not work, for errors that do not say so themselves. Nobody is told without a window,
/// which is looked for once there is something to say.
func attempt(
    in window: @autoclosure @escaping () -> NSWindow?, failure: String? = nil,
    _ work: @escaping () async throws -> Void
) {
    Task {
        do {
            try await work()
        } catch where !error.isCancellation {
            guard let window = window() else { return }
            let alert = NSAlert(error: error)
            if let failure {
                alert.messageText = failure
                alert.informativeText = error.localizedDescription
            }
            await alert.beginSheetModal(for: window)
        } catch {}
    }
}
