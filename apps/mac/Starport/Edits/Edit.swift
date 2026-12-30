import AppKit
import StarportCore

/// A file from a server that was opened in another app. Whenever that app saves it, it is uploaded.
final class Edit {
    enum State {
        /// Being looked up on the server or, given a job, downloaded.
        case opening(Job?)
        /// The server has what is in the file.
        case settled
        /// The file was written to. Finding out whether that made a difference.
        case checking
        case uploading(Job)
        /// It did not work, for reasons that tend to go away by themselves.
        case waiting(String)
        /// The server has something else than what was opened, or nothing at all.
        case conflict(theirs: String?)
        case refused(any Error)
    }

    /// Apps may take a moment to write a file. This long without a change means that they are done.
    static var quiet = Duration.milliseconds(400)
    static var firstRetry = Duration.seconds(10)

    private(set) var copy: WorkingCopy
    let folder: URL
    private(set) weak var center: EditCenter?
    private(set) var state = State.settled {
        didSet {
            // Nobody should have to answer a question that has settled itself.
            if !needsDecision { dismissQuestion() }
            center?.changed(self)
        }
    }
    /// Open while the user is being asked what to do.
    var question: NSWindow?
    weak var questionParent: NSWindow?
    /// When this last arrived on the server, since Starport was started.
    private(set) var uploaded: Date?

    /// Knows what of the file is on the server, and what to do if it does not get there.
    private let tracker = EditTracker()
    private var opening: Task<Void, any Error>?
    private var worker: Task<Void, Never>?
    private var replacingTheirs = false
    private var retry: Task<Void, Never>?
    /// In a row, and since the user was told.
    var failures: Int { Int(tracker.failures()) }
    /// What the current upload or download goes over.
    private weak var connection: Connection?
    /// The sudo mode of the tab that this goes through. Never restore it from a working copy, or share it
    /// with another tab.
    var sudoConnection: Connection? {
        get { elevated?.isClosed == false ? elevated : nil }
        set { elevated = newValue }
    }
    private weak var elevated: Connection?

    init(_ copy: WorkingCopy, in folder: URL, center: EditCenter) {
        self.copy = copy
        self.folder = folder
        self.center = center
    }

    var file: URL { folder.appending(path: copy.file) }
    // Server folders never begin with a dot, including in restored working copies.
    private var outgoing: URL { folder.appending(path: ".outgoing") }
    private var incoming: URL { folder.appending(path: ".incoming") }

    var path: RemotePath { RemotePath(bytes: copy.path) }
    var name: String { path.displayName }

    /// Whether quitting now would leave the server without the latest changes.
    var isUnsent: Bool {
        switch state {
        case .opening, .settled: copy.digest != nil && tracker.settled() != nil && isTouched
        case .checking, .uploading, .waiting, .conflict, .refused: true
        }
    }

    /// Whether the file was written to since it was the same as on the server.
    private var isTouched: Bool {
        tracker.isTouched(now: FileStamp(file))
    }

    // MARK: Opening

    /// Makes sure that the file is what the server has, unless there are changes to it here.
    func prepare() async throws {
        copy.used = .now
        if copy.digest != nil { try copy.save(in: folder) }
        if case .checking = state { await worker?.value }
        if opening == nil, case .settled = state, !isTouched || copy.digest == nil {
            opening = Task { try await download() }
        }
        guard let opening else { return }
        try await withTaskCancellationHandler {
            try await opening.value
        } onCancel: {
            opening.cancel()
        }
    }

    private func download() async throws {
        state = .opening(nil)
        defer {
            opening = nil
            if case .opening = state { state = .settled }
        }
        let connection = try connect()
        if let version = copy.version, tracker.settled() != nil, FileStamp(file) != nil,
            try await connection.session.version(path) == version
        {
            return
        }
        try await fetch(over: connection, replacing: tracker.settled())
    }

    private func connect() throws -> Connection {
        guard let center else { throw CancellationError() }
        let connection = try sudoConnection ?? center.connection(to: copy.server)
        self.connection = connection
        return connection
    }

    /// Replaces the file with what the server has, unless it is written to in the meantime.
    private func fetch(over connection: Connection, replacing expected: FileStamp?) async throws {
        let job = connection.session.fetch(remote: path, local: incoming.path)
        state = .opening(job)
        let version = try await job.run().version
        let digest = try await WorkingCopy.digest(of: incoming)
        // If it was, the next upload will notice the conflict.
        let now = FileStamp(file)
        guard now == nil || now == expected else { return }
        try FileManager.default.createDirectory(
            at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        // In one step, so that an app that has the file open never sees half of it.
        guard rename(incoming.path, file.path) == 0 else { throw CocoaError(.fileWriteUnknown) }
        tracker.settle(now: FileStamp(file))
        var updated = copy
        updated.version = version
        updated.digest = digest
        // Without the record, later changes would be lost if Starport quit.
        try updated.save(in: folder)
        copy = updated
    }

    // MARK: Uploading

    /// Something happened near the file. Uploads it if it was changed.
    func look() {
        guard worker == nil, copy.digest != nil, tracker.isNew(now: FileStamp(file)) else { return }
        if case .conflict = state { return }
        start()
    }

    private func start() {
        retry?.cancel()
        retry = nil
        state = .checking
        worker = Task {
            await work()
            worker = nil
        }
    }

    private func work() async {
        repeat {
            guard let stamp = await rest() else { break }
            tracker.attempt(now: stamp)
            do {
                let digest = try await WorkingCopy.copy(file, to: outgoing)
                guard FileStamp(file) == stamp else { continue }
                if replacingTheirs || tracker.needsUpload(isSame: digest == copy.digest) {
                    try await upload(digest)
                }
                tracker.settle(now: stamp)
            } catch {
                await handle(error)
                return
            }
        } while isTouched && !Task.isCancelled
        try? FileManager.default.removeItem(at: outgoing)
        state = Task.isCancelled && isTouched ? .waiting(String(localized: "Stopped.")) : .settled
    }

    /// Waits until nobody is writing to the file.
    private func rest() async -> FileStamp? {
        var last = FileStamp(file)
        while !Task.isCancelled {
            try? await Task.sleep(for: Self.quiet)
            let now = FileStamp(file)
            if now == last { return now }
            last = now
        }
        return nil
    }

    private func upload(_ digest: String) async throws {
        let connection = try connect()
        while true {
            try Task.checkCancellation()
            let target = path
            let job = tracker.keepsBoth()
                ? connection.session.storeCopy(local: outgoing.path, remote: target)
                : connection.session.store(local: outgoing.path, remote: target, expected: copy.version)
            state = .uploading(job)
            let outcome: Outcome
            do {
                outcome = try await job.run()
            } catch let error as StarportError where target != path && !tracker.keepsBoth()
                && (error.kind == .remoteChanged || error.kind == .notFound)
            {
                // The old name disappeared. Check the same base version at the new one.
                continue
            }
            if tracker.keepsBoth(), let stored = outcome.remote {
                copy.path = stored.bytes
            } else if target != path {
                // The rename may have moved the completed upload. Never roll the path back.
                let moved = path
                guard try await versionOnServer() == outcome.version, path == moved else { continue }
            }
            copy.version = outcome.version
            break
        }
        copy.digest = digest
        copy.used = .now
        replacingTheirs = false
        tracker.uploaded()
        uploaded = .now
        // If this fails, the next start finds that the server has the same content already.
        try? copy.save(in: folder)
        connection.changed(path.parent())
    }

    private func handle(_ error: any Error) async {
        // Also if the user did not want to enter a password. They know that this stops it.
        let failure: EditFailure = if Task.isCancelled || error.isCancellation {
            .stopped
        } else if let problem = error as? StarportError {
            .failed(kind: problem.kind)
        } else {
            .other
        }
        switch tracker.failed(failure: failure, firstPauseMilliseconds: UInt64(Self.firstRetry / .milliseconds(1))) {
        case .stop:
            state = .waiting(String(localized: "Stopped."))
        case .compare:
            do {
                state = .conflict(theirs: try await versionOnServer())
                center?.complain(about: self)
            } catch {
                await handle(error)
            }
        case .wait(let milliseconds, let tell):
            state = .waiting(error.localizedDescription)
            if tell { center?.complain(about: self) }
            retry = Task {
                try? await Task.sleep(for: .milliseconds(milliseconds))
                if !Task.isCancelled { tryAgain() }
            }
        case .refuse:
            state = .refused(error)
            center?.complain(about: self)
        }
    }

    private func versionOnServer() async throws -> String? {
        do {
            return try await connect().session.version(path)
        } catch let error as StarportError where error.kind == .notFound {
            return nil
        }
    }

    // MARK: Control

    func tryAgain() {
        guard worker == nil, isUnsent else { return }
        if case .conflict = state { return }
        tracker.retry()
        start()
    }

    /// Asks to enter sudo mode in a tab for that server. Everything that is saved while it lasts goes
    /// through it.
    func enterSudo(in window: NSWindow) {
        guard case .refused = state else { return }
        let target = path
        attempt(in: window) { [self] in
            let elevated = try await BrowserWindowController.enterSudo(
                on: connect(), at: target.parent(), for: String(localized: "Saving “\(target.text)”"))
            guard case .refused = state, target == path else { return }
            sudoConnection = elevated
            tryAgain()
        }
    }

    /// Does nothing to what is waiting for the user.
    func tryAgainIfWaiting() {
        if case .waiting = state { tryAgain() }
    }

    func stop() {
        opening?.cancel()
        worker?.cancel()
        retry?.cancel()
        retry = nil
    }

    func disconnected(_ connection: Connection) {
        guard self.connection === connection else { return }
        opening?.cancel()
        if case .uploading = state { worker?.cancel() }
    }

    func moved(from old: RemotePath, to new: RemotePath, isFolder: Bool) {
        guard path.isInside(old) else { return }
        // On S3, a folder may have the same name as this file, and is something else.
        if copy.server.kind.isS3, isFolder == (path == old) { return }
        copy.path = new.bytes + path.bytes.dropFirst(old.bytes.count)
        do { try copy.save(in: folder) } catch { NSLog("Cannot save where %@ is now: %@", folder.path, "\(error)") }
        center?.changed(self)
    }

    func forgetUpload() { uploaded = nil }

    // MARK: Conflicts

    /// Uploads this version in place of what is there now, but not of anything that comes later.
    func replaceTheirs() {
        guard case .conflict(let theirs) = state, worker == nil else { return }
        replacingTheirs = true
        copy.version = theirs
        start()
    }

    func keepBoth() {
        guard case .conflict = state, worker == nil else { return }
        replacingTheirs = false
        tracker.keepBoth()
        start()
    }

    /// What was changed here goes to the Trash.
    func useTheirs() async throws {
        guard case .conflict = state, worker == nil, opening == nil else { return }
        // Whoever opens the file in the meantime waits for this.
        let replacing = Task { try await replaceWithTheirs() }
        opening = replacing
        try await replacing.value
    }

    private func replaceWithTheirs() async throws {
        defer {
            opening = nil
            look()
        }
        let before = state
        do {
            let mine = FileStamp(file)
            replacingTheirs = false
            try trashChanges()
            try await fetch(over: connect(), replacing: mine)
            if case .opening = state { state = .settled }
        } catch {
            state = before
            throw error
        }
    }

    /// A copy of them, as the app that has the file open would follow it into the Trash.
    func trashChanges() throws {
        guard FileStamp(file) != nil else { return }
        let discarded = folder.appending(path: ".discarded")
        try? FileManager.default.removeItem(at: discarded)
        try FileManager.default.createDirectory(at: discarded, withIntermediateDirectories: true)
        let copy = discarded.appending(path: file.lastPathComponent)
        try FileManager.default.copyItem(at: file, to: copy)
        try center?.trash(copy)
        try FileManager.default.removeItem(at: discarded)
    }
}
