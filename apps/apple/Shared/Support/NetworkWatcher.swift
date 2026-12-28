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

#if os(macOS)
final class LocalNetworkAccess {
    enum Event { case blocked, ready, changed }
    private let events: AsyncStream<Event>
    let updates: AsyncStream<Event>.Continuation

    init() {
        (events, updates) = AsyncStream.makeStream()
    }

    /// A connected UDP socket checks the path without sending a datagram or opening another
    /// session on the server. Only wait for a decision if the path reports a privacy block.
    func wait(for server: SavedServer) async -> Bool {
        // Don't send SSH aliases or names behind a jump host to the system resolver.
        let host = NWEndpoint.Host(server.host)
        let probe: NWConnection?
        if case .name = host, !server.host.lowercased().hasSuffix(".local") {
            probe = nil
        } else if server.through?.isEmpty == false {
            probe = nil
        } else {
            probe = NWConnection(host: host, port: 9, using: .udp)
        }
        probe?.stateUpdateHandler = { [weak probe, updates] state in
            switch state {
            case .waiting where probe?.currentPath?.unsatisfiedReason == .localNetworkDenied:
                updates.yield(.blocked)
            case .ready: updates.yield(.ready)
            case .failed, .cancelled: updates.finish()
            default: break
            }
        }
        probe?.start(queue: .main)

        func timeout(after delay: Duration) -> Task<Void, Never> {
            Task {
                try? await Task.sleep(for: delay)
                if !Task.isCancelled { updates.finish() }
            }
        }
        // Allow a path change already in flight to arrive, even for an SSH alias.
        var timer = timeout(after: .milliseconds(400))
        defer {
            timer.cancel()
            probe?.cancel()
            updates.finish()
        }
        var blocked = false
        for await event in events {
            switch event {
            case .changed: return true
            case .ready: if blocked { return true }
            case .blocked:
                guard !blocked else { continue }
                blocked = true
                timer.cancel()
                timer = timeout(after: .seconds(15))
            }
        }
        return false
    }
}
#endif
