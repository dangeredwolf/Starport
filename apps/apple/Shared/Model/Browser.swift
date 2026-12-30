import Foundation
import StarportCore

/// Where a window is, where it has been, and what it is waiting for.
final class Browser {
    struct Location: Equatable {
        let server: SavedServer
        /// Unknown until connected, if the server decides where to start.
        var folder: RemotePath?
    }

    enum State {
        /// No server chosen.
        case empty
        case loading
        case ready
        case failed(any Error)
    }

    private let app: AppContext
    private(set) var location: Location?
    private(set) var connection: Connection?
    private(set) var state = State.empty
    /// Also true while a listing that is already shown is being updated.
    private(set) var isLoading = false
    private var back: [Location] = []
    private var forward: [Location] = []
    private var task: Task<Void, Never>?
    private var sudoWatch: Task<Void, Never>?
    private let observers = Observers()

    /// The state, the location or `isLoading` changed.
    var onChange: () -> Void = {}
    /// There is something new to show. Names the item to select, if there is a reason to.
    var onContents: (_ items: [FileItem], _ select: Data?) async -> Void = { _, _ in }

    var folder: RemotePath? { location?.folder }

    init(app: AppContext) {
        self.app = app
        observers.observe(Connection.didChangeFolder) { [weak self] notification in
            guard let self, notification.object as? Connection === connection,
                notification.userInfo?[Connection.folderKey] as? RemotePath == folder
            else { return }
            refresh()
        }
        observers.observe(Connections.didChange, from: app.connections) { [weak self] notification in
            guard let self, let connection,
                notification.userInfo?["closed"] as? Connection === (connection.ordinary ?? connection)
            else { return }
            disconnected()
        }
        observers.observe(AppContext.networkDidChange, from: app) { [weak self] _ in
            guard let self else { return }
            #if os(macOS)
            localAccess?.updates.yield(.changed)
            #endif
            guard case .failed(let error as StarportError) = state, error.isTransient else { return }
            reload()
        }
    }

    // MARK: Sudo

    /// How long sudo mode may go unused, in seconds.
    static var sudoLimit = sudoLimitSeconds()

    /// Stays in sudo mode until `exitSudo`, or until it was not used for a while. What is shown already
    /// stays, as whoever wanted something done as root is about to change it. Returns whether that is
    /// possible, as somebody may have disconnected or gone elsewhere since.
    @discardableResult
    func enterSudo(_ elevated: Connection) -> Bool {
        guard let connection, elevated.ordinary === connection, !connection.isClosed else {
            elevated.close()
            return false
        }
        self.connection = elevated
        watchSudo(elevated)
        if case .ready = state, !isLoading { onChange() } else { load(select: nil) }
        return true
    }

    /// Not everybody remembers to leave.
    private func watchSudo(_ elevated: Connection) {
        sudoWatch?.cancel()
        sudoWatch = Task { [weak self, weak elevated] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(Double(min(Self.sudoLimit, 15))))
                guard !Task.isCancelled, let self, let elevated, connection === elevated else { return }
                // Another tab may share it, and may have been faster.
                if elevated.isClosed || isUnused(elevated) { exitSudo() }
            }
        }
    }

    private func isUnused(_ elevated: Connection) -> Bool {
        elevated.session.idleSeconds() >= Self.sudoLimit
            && !app.transfers.active.contains { $0.involves(elevated) }
    }

    /// Transfers cannot be resumed, so if the user only goes elsewhere, they get to finish.
    func exitSudo(reload: Bool = true, stopsTransfers: Bool = true) {
        guard let elevated = connection, let ordinary = elevated.ordinary else { return }
        sudoWatch?.cancel()
        task?.cancel()
        if stopsTransfers {
            app.transfers.cancelDirect(on: elevated)
            elevated.close()
        } else {
            app.transfers.closeWhenUnused(elevated)
        }
        connection = ordinary
        if reload { load(select: nil) }
    }

    // MARK: Going places

    var canGoBack: Bool { !back.isEmpty }
    var canGoForward: Bool { !forward.isEmpty }
    var canGoUp: Bool { folder.map { $0 != $0.parent() } ?? false }

    func open(_ server: SavedServer, folder: RemotePath? = nil, select: Data? = nil) {
        if let location {
            back.append(location)
            if back.count > 100 { back.removeFirst() }
        }
        forward = []
        go(to: Location(server: server, folder: folder), select: select)
    }

    func open(_ folder: RemotePath, select: Data? = nil) {
        guard let server = location?.server, folder != self.folder else { return }
        open(server, folder: folder, select: select)
    }

    func goBack() {
        guard let target = back.popLast(), let location else { return }
        forward.append(location)
        go(to: target, select: nameOfChild(leadingFrom: target, to: location))
    }

    func goForward() {
        guard let target = forward.popLast(), let location else { return }
        back.append(location)
        go(to: target, select: nameOfChild(leadingFrom: target, to: location))
    }

    func goUp() {
        guard canGoUp, let folder else { return }
        open(folder.parent(), select: folder.name())
    }

    /// The folder of the vault that is shown, unless that is locked.
    var openVault: RemotePath? {
        guard let folder, let connection else { return nil }
        return connection.session.openVault(path: folder)
    }

    func goHome() {
        guard let server = location?.server else { return }
        open(server)
    }

    /// So that going back selects what was just left.
    private func nameOfChild(leadingFrom target: Location, to left: Location) -> Data? {
        guard target.server.id == left.server.id, let folder = target.folder else { return nil }
        return left.folder?.nameBelow(folder: folder)
    }

    private func go(to location: Location, select: Data?) {
        self.location = location
        do {
            let ordinary = try app.connections.open(location.server)
            // If its address was changed, that has closed what was shown here, and with it where we are.
            self.location = location
            if connection?.ordinary !== ordinary {
                exitSudo(reload: false, stopsTransfers: false)
                connection = ordinary
            }
        } catch {
            exitSudo(reload: false, stopsTransfers: false)
            connection = nil
            fail(error)
            return
        }
        load(select: select)
    }

    // MARK: Loading

    /// Asks again. What is shown stays until the answer is there.
    func refresh(select: Data? = nil) {
        guard location != nil, connection != nil else { return }
        load(fresh: true, select: select)
    }

    /// Starts over after a failure, with a new connection if the old one was given up.
    func reload() {
        guard let location else { return }
        go(to: location, select: nil)
    }

    func stop() {
        guard isLoading else { return }
        task?.cancel()
        isLoading = false
        if case .loading = state { state = .failed(CancellationError()) }
        onChange()
    }

    #if os(macOS)
    private(set) var localAccess: LocalNetworkAccess?
    #endif

    private func load(fresh: Bool = false, select: Data?, canRetry: Bool = true) {
        guard let connection, let location else { return }
        task?.cancel()
        isLoading = true
        let isUpdate = if case .ready = state, fresh { true } else { false }
        let known = isUpdate ? nil : location.folder.flatMap(connection.lastKnownContents)
        #if os(macOS)
        // A path change may arrive before the socket failure that prompted it.
        localAccess = nil
        if #available(macOS 15, *), canRetry, !connection.isEstablished, !isUpdate, known == nil {
            localAccess = LocalNetworkAccess()
        }
        let access = localAccess
        #endif
        if !isUpdate { state = .loading }
        onChange()
        task = Task {
            #if os(macOS)
            defer { if localAccess === access { localAccess = nil } }
            #endif
            do {
                let selectedFromKnown = select.map { raw in
                    known?.contains { $0.rawName == raw } == true
                } ?? false
                if let known {
                    await onContents(known, select)
                    guard !Task.isCancelled else { return }
                    state = .ready
                    onChange()
                }
                let folder: RemotePath
                if let known = location.folder {
                    folder = known
                } else {
                    folder = try await connection.startFolder(for: location.server)
                    guard !Task.isCancelled else { return }
                    self.location?.folder = folder
                    onChange()
                }
                let items = try await connection.contents(of: folder, fresh: fresh)
                guard !Task.isCancelled else { return }
                await onContents(items, selectedFromKnown ? nil : select)
                guard !Task.isCancelled else { return }
                state = .ready
                isLoading = false
                onChange()
            } catch {
                // Otherwise somebody else has taken over.
                guard !Task.isCancelled else { return }
                #if os(macOS)
                // The first socket can fail while the Local Network alert is still on screen.
                if let access, !connection.isEstablished,
                    (error as? StarportError)?.kind == .unreachable,
                    await access.wait(for: location.server)
                {
                    guard !Task.isCancelled else { return }
                    load(fresh: fresh, select: select, canRetry: false)
                    return
                }
                #endif
                if !Task.isCancelled { fail(error) }
            }
        }
    }

    private func fail(_ error: any Error) {
        isLoading = false
        state = .failed(error)
        onChange()
    }

    private func disconnected() {
        exitSudo(reload: false)
        task?.cancel()
        isLoading = false
        connection = nil
        location = nil
        back = []
        forward = []
        state = .empty
        onChange()
    }
}
