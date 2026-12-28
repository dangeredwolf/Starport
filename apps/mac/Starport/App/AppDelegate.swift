import AppKit
import StarportCore

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation {
    private var context: AppContext?
    private var windows: [BrowserWindowController] = []
    private var shortcuts: ShortcutSupport?
    private var cloud: CloudSync?
    private var settings: SettingsWindowController?
    private var menuBarItem: MenuBarItem?
    private(set) var updates: (any Updating)?
    private let notices = Notices()
    private let updateNotice = UUID()
    private let observers = Observers()
    private var signals: [any DispatchSourceSignal] = []
    /// Tests bring their own context and windows.
    private let isTesting = NSClassFromString("XCTestCase") != nil

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSApp.mainMenu = MainMenu.make()
        if isTesting {
            NSApp.setActivationPolicy(.accessory)
        } else {
            let context = AppContext.standard()
            context.watchNetwork()
            self.context = context
            shortcuts = ShortcutSupport(app: context) { [weak self] in self?.show($0, folder: $1) }
            shortcuts?.register()
            if !AppContext.isTrial {
                cloud = CloudSync(
                    list: context.servers, folder: context.folder,
                    activation: NSApplication.didBecomeActiveNotification)
            }
            quitWhenTold()
            Staging.removeLeftovers()
            let transfers = context.transfers
            Staging.removeAbandoned { await transfers.baggage() }
            observers.observe(Preferences.didChange) { [weak self] _ in self?.preferencesChanged() }
            observers.observe(TransferCenter.didFinish, from: context.transfers) { [weak self] in
                self?.tell(about: $0.object as? Transfer)
            }
            observers.observe(TransferCenter.didFail, from: context.transfers) { [weak self] in
                self?.tell(about: $0.object as? Transfer)
            }
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        let isHidden = LoginItem.hasLaunchedUs && Preferences.settings.launch == .background
        if windows.isEmpty, !isHidden { newWindow(nil) }
        guard !isTesting else { return }
        if !AppContext.isTrial {
            LoginItem.reconcile()
            #if !MAC_APP_STORE
            if Updates.areAvailable { updates = Updates { [weak self] in self?.updatesChanged() } }
            #endif
        }
        updatePresence()
        if !isHidden { NSApp.activate() }
        // What was saved while offline, or shortly before quitting.
        context?.edits.restore()
        context?.drives.start()
        context?.tunnels.startWanted()
    }

    func makeWindow(_ context: AppContext) -> BrowserWindowController {
        let controller = BrowserWindowController(app: context)
        windows.append(controller)
        updatePresence()
        return controller
    }

    func closed(_ controller: BrowserWindowController) {
        windows.removeAll { $0 === controller }
        updatePresence()
    }

    // MARK: In the menu bar

    /// With an icon there, we do not need one in the Dock while there are no windows.
    private func updatePresence() {
        guard !isTesting, let context else { return }
        let isInMenuBar = Preferences.settings.stayInBackground
        if isInMenuBar, menuBarItem == nil {
            menuBarItem = MenuBarItem(app: context, delegate: self)
        } else if !isInMenuBar {
            menuBarItem = nil
        }
        let hasWindows = !windows.isEmpty || settings != nil || updates?.isShowing == true
        let policy: NSApplication.ActivationPolicy = isInMenuBar && !hasWindows ? .accessory : .regular
        guard NSApp.activationPolicy() != policy else { return }
        NSApp.setActivationPolicy(policy)
        if policy == .regular {
            // The menus only appear if we are activated after that.
            Task { NSApp.activate() }
        }
    }

    private func preferencesChanged() {
        updatePresence()
        if !AppContext.isTrial { LoginItem.update() }
    }

    /// From the menu bar.
    func bringBack() {
        let front = windows.first { $0.window?.isMainWindow == true } ?? windows.last
        guard let front else {
            newWindow(nil)
            NSApp.activate()
            return
        }
        front.window?.deminiaturize(nil)
        front.showWindow(nil)
        NSApp.activate()
    }

    /// Unless a window shows the server already.
    func bringBack(_ server: SavedServer) {
        if let window = windows.first(where: { $0.browser.connection?.server.id == server.id }) {
            window.window?.deminiaturize(nil)
            window.showWindow(nil)
        } else {
            show(server)
        }
        NSApp.activate()
    }

    @objc func showSettings(_ sender: Any?) {
        let settings = settings ?? SettingsWindowController(updates: updates) { [weak self] in
            self?.settings = nil
            self?.updatePresence()
        }
        self.settings = settings
        updatePresence()
        settings.showWindow(nil)
        NSApp.activate()
    }

    // MARK: Updates

    @objc func checkForUpdates(_ sender: Any?) { updates?.check() }

    private func updatesChanged() {
        updatePresence()
        if let version = updates?.waiting {
            notices.post(
                id: updateNotice, title: String(localized: "Starport \(version) is available"),
                body: String(localized: "To install it, use the Starport icon in the menu bar."), isUrgent: false)
        } else {
            notices.withdraw(updateNotice)
        }
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        guard item.action == #selector(checkForUpdates) else { return true }
        if let updates { item.title = updates.title }
        return updates?.canCheck == true
    }

    // MARK: Windows

    /// The user may have moved on to something else by the time a transfer is done.
    private func tell(about transfer: Transfer?) {
        guard let transfer, Preferences.settings.notifyWhenDone,
            !transfer.problems.isEmpty || Preferences.isWorthTelling(transfer.time)
        else { return }
        let status = TransferStatus(transfer)
        notices.post(id: UUID(), title: status.title, body: status.detail, isUrgent: false)
    }

    @objc func newWindow(_ sender: Any?) { openWindow() }

    @discardableResult
    func openWindow() -> BrowserWindowController? {
        guard let context else { return nil }
        let last = NSApp.mainWindow
        let controller = makeWindow(context)
        if let window = controller.window, let last, last.windowController is BrowserWindowController {
            window.setFrameTopLeftPoint(
                window.cascadeTopLeft(from: NSPoint(x: last.frame.minX + 20, y: last.frame.maxY - 20)))
        }
        controller.showWindow(nil)
        return controller
    }

    /// From a click on a link such as `sftp://example.com/var/www`, or with files from the Share menu or
    /// that were dropped on the icon in the Dock.
    func application(_ application: NSApplication, open urls: [URL]) {
        guard let context else { return }
        for url in urls where !url.isFileURL {
            if let server = context.servers.server(for: url) { idleWindow(context).openLink(to: server) }
        }
        let files = urls.filter(\.isFileURL)
        if !files.isEmpty {
            let (claimed, baggage) = Staging.claimShared(files)
            offer(claimed, baggage: baggage)
        }
    }

    private func show(_ server: SavedServer, folder: RemotePath? = nil) {
        guard let context else { return }
        idleWindow(context).browser.open(server, folder: folder)
    }

    /// One that shows no server and is not asking for one either, or else a new one.
    private func idleWindow(_ context: AppContext) -> BrowserWindowController {
        let idle = windows.first {
            if case .empty = $0.browser.state { $0.window?.attachedSheet == nil } else { false }
        }
        let controller = idle ?? makeWindow(context)
        controller.showWindow(nil)
        return controller
    }

    /// In the window that was used last, as that is most likely where they should go.
    private func offer(_ files: [URL], baggage: Staging? = nil) {
        let front = NSApp.orderedWindows.lazy.compactMap { $0.windowController as? BrowserWindowController }.first
        guard let controller = front ?? windows.first ?? openWindow() else { return }
        controller.showWindow(nil)
        controller.window?.deminiaturize(nil)
        controller.offer(files, baggage: baggage)
        NSApp.activate()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows && windows.isEmpty { newWindow(nil) }
        return true
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let context else { return .terminateNow }
        // All others go on the next time.
        let transfers = context.transfers.endingWithApp + context.syncs.count
        let warning = QuitWarning(transfers: transfers, unsent: context.edits.unsent.map(\.name) + context.drives.unsent)
        if let warning {
            let alert = NSAlert()
            alert.messageText = warning.title
            alert.informativeText = warning.detail
            alert.addButton(withTitle: String(localized: "Quit"))
            alert.addButton(withTitle: String(localized: "Cancel"))
            guard alert.runModal() == .alertFirstButtonReturn else { return .terminateCancel }
        }
        stop(context) { NSApp.reply(toApplicationShouldTerminate: true) }
        return .terminateLater
    }

    /// Ends all work, and puts the drives away. That takes a moment, and `done` is called after it.
    private func stop(_ context: AppContext, then done: @escaping () -> Void) {
        context.edits.stop()
        let syncs = context.syncs
        syncs.forEach { $0.stop() }
        let drives = context.drives.stop()
        // So that the ports on the servers are free again.
        let tunnels = context.tunnels.stopAll()
        // Without us, Finder would have to wait for nobody. But that is no reason to stay forever.
        Self.finish(within: .seconds(8), then: done) {
            await context.transfers.stop()
            for sync in syncs { await sync.ended() }
            await tunnels?.value
            await drives?.value
        }
    }

    /// Calls `done` when `work` is over or `limit` has passed, whichever comes first, and only once.
    static func finish(
        within limit: Duration, then done: @escaping () -> Void, _ work: @escaping () async -> Void
    ) {
        var isDone = false
        func end() {
            guard !isDone else { return }
            isDone = true
            done()
        }
        let patience = Task {
            try? await Task.sleep(for: limit)
            guard !Task.isCancelled else { return }
            end()
        }
        Task {
            await work()
            patience.cancel()
            end()
        }
    }

    /// AppKit does not care about signals, which would end us right away and leave dead drives in Finder.
    private func quitWhenTold() {
        signals = [SIGTERM, SIGINT, SIGHUP].compactMap { number in
            // With `nohup`, for example, whoever has started us does not want that.
            guard unsafeBitCast(signal(number, hear), to: Int.self) != unsafeBitCast(SIG_IGN, to: Int.self) else {
                signal(number, SIG_IGN)
                return nil
            }
            let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
            source.setEventHandler { [weak self] in
                MainActor.assumeIsolated { self?.quitNow() }
            }
            source.activate()
            return source
        }
    }

    /// Without asking, as there may be nobody to answer. AppKit would also refuse to while a sheet is open.
    private func quitNow() {
        guard let context else { exit(0) }
        stop(context) {
            context.previews.removeAll()
            exit(0)
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        context?.previews.removeAll()
        #if MAC_APP_STORE
        SandboxAccess.current?.close()
        #endif
    }

}

/// Only keeps a signal from ending us. Unlike with `SIG_IGN`, it still ends the programs that we start.
nonisolated private func hear(_ signal: Int32) {}

/// What there is to say before quitting. Nothing if all work is done.
struct QuitWarning {
    let title: String
    let detail: String

    /// `transfers` is how many do not go on the next time, and `unsent` are names of files that were changed but
    /// are not on the server.
    init?(transfers: Int, unsent: [String]) {
        guard transfers > 0 || !unsent.isEmpty else { return nil }
        title = transfers > 0
            ? String(localized: "Quit while files are being transferred?")
            : String(localized: "Quit before your changes are on the server?")
        var lines: [String] = []
        if transfers > 0 {
            lines.append(
                transfers == 1
                    ? String(localized: "A transfer is still running and will be stopped.")
                    : String(localized: "\(transfers) transfers are still running and will be stopped."))
        }
        if !unsent.isEmpty {
            let files = unsent.count == 1 ? Words.quoted(unsent[0]) : Words.files(UInt64(unsent.count))
            lines.append(
                String(localized: """
                You changed \(files), but the server does not have the changes yet. Starport keeps them \
                and tries again the next time you open it.
                """))
        }
        detail = lines.joined(separator: "\n\n")
    }
}
