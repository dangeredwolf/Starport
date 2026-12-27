import Foundation
import Network

/// Dead connections look fine until used, and then take time to be noticed. So replace them when there is
/// reason to think that they are dead, such as that this device is now on another network.
final class NetworkWatcher {
    private let monitor = NWPathMonitor()
    private let onChange: () -> Void
    private var last: NWPath?

    init(onChange: @escaping () -> Void) {
        self.onChange = onChange
        monitor.pathUpdateHandler = { [weak self] path in
            MainActor.assumeIsolated {
                guard let self else { return }
                defer { self.last = path }
                if let last = self.last, last != path { self.onChange() }
            }
        }
        monitor.start(queue: .main)
    }
}

extension AppContext {
    static let networkDidChange = Notification.Name("NetworkDidChange")

    func networkChanged() {
        connections.networkChanged()
        NotificationCenter.default.post(name: Self.networkDidChange, object: self)
    }
}
