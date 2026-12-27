import Foundation
import StarportCore

/// Ports that lead through SSH servers, as long as the app is running.
final class Tunnels {
    /// There are others, or one of them is doing better or worse than before.
    nonisolated static let didChange = Notification.Name("TunnelsDidChange")

    private unowned let app: AppContext
    private let center: TunnelCenter
    private let observers = Observers()

    nonisolated private final class Announcer: TunnelObserver {
        func tunnelsChanged() { NotificationCenter.default.post(name: Tunnels.didChange, object: nil) }
    }

    init(app: AppContext, folder: URL) {
        self.app = app
        center = TunnelCenter(folder: folder.path, observer: Announcer())
        observers.observe(AppContext.networkDidChange, from: app) { [center] _ in center.networkChanged() }
        observers.observe(ServerList.didChange, from: app.servers) { [weak self] _ in self?.serversChanged() }
    }

    /// In the order in which they were added.
    var reports: [TunnelReport] { center.reports(known: app.servers.known) }

    /// To be filled in.
    static func new() -> SavedTunnel {
        SavedTunnel(id: UUID().uuidString, name: "", through: [], forwards: [newForward], startsWithApp: false)
    }

    static var newForward: TunnelForward {
        TunnelForward(kind: .local, listen: "", destination: "", isExposed: false)
    }

    /// The SSH servers that a tunnel could go to.
    func servers(for tunnel: SavedTunnel) -> JumpChoices {
        JumpChoices(id: nil, through: tunnel.through, known: app.servers.known, isOptional: false)
    }

    /// Adds the tunnel, or updates the one with the same identity. Fails if it could never work.
    func save(_ tunnel: SavedTunnel) throws {
        if try center.save(tunnel: tunnel, known: app.servers.known) { start(tunnel.id) }
    }

    /// Fails if the tunnel could never work, whether or not other devices may use it.
    func check(_ tunnel: SavedTunnel) throws { try tunnel.check(known: app.servers.known) }

    /// Also stops it.
    func remove(_ id: String) throws { try center.remove(id: id) }

    /// Whatever goes wrong is to be found in the report.
    func start(_ id: String) {
        guard let report = reports.first(where: { $0.tunnel.id == id }) else { return }
        // Questions are about its SSH server.
        let questions = Questions(
            server: SavedServer(host: report.server ?? report.title), secrets: app.secrets,
            certificates: app.certificates, dialogs: app.dialogs)
        center.start(id: id, known: app.servers.known, ssh: app.ssh, prompter: questions)
    }

    func stop(_ id: String) { center.stop(id: id) }

    /// Those that lead through a server that is a different one now have to start over.
    private func serversChanged() {
        for id in center.serversChanged(known: app.servers.known) { start(id) }
    }

    /// For when the app has started.
    func startWanted() {
        for report in reports where report.tunnel.startsWithApp { start(report.tunnel.id) }
    }

    /// For when the app is about to end. Nothing if there is none to stop.
    func stopAll() -> Task<Void, Never>? {
        guard reports.contains(where: \.isActive) else { return nil }
        return Task { [center] in await center.stopAll() }
    }
}
