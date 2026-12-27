import Foundation

/// Notification observers that go away together with their owner. Handlers always run on the main
/// thread: right away for what is posted there, or else as soon as it gets to it.
final class Observers {
    nonisolated(unsafe) private var tokens: [any NSObjectProtocol] = []

    func observe(
        _ name: Notification.Name, from object: AnyObject? = nil,
        _ handler: @escaping (Notification) -> Void
    ) {
        nonisolated(unsafe) let handler = handler
        let token = NotificationCenter.default.addObserver(
            forName: name, object: object, queue: nil
        ) { notification in
            nonisolated(unsafe) let notification = notification
            if Thread.isMainThread {
                MainActor.assumeIsolated { handler(notification) }
            } else {
                // The system posts some on queues of its own, such as those of the File Provider.
                DispatchQueue.main.async { handler(notification) }
            }
        }
        tokens.append(token)
    }

    deinit {
        tokens.forEach(NotificationCenter.default.removeObserver)
    }
}
