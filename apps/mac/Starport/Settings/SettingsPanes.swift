import AppKit
import StarportCore

final class GeneralPane: SettingsPane {
    private let updates: (any Updating)?
    private let activation = Observers()

    init(title: String, updates: (any Updating)? = nil) {
        self.updates = updates
        super.init(title: title)
    }

    override func fill() {
        addChoice(
            String(localized: "At login:"),
            [
                (LaunchMode.never, String(localized: "Do Not Open")), (.background, String(localized: "Start in Background")),
                (.window, String(localized: "Open a Window")),
            ],
            get: { Preferences.settings.launch }, set: { .launch(value: $0) })
        let approve = SettingButton(title: String(localized: "Allow in System Settings…"), target: nil, action: nil)
        approve.onClick = { _ in LoginItem.openSystemSettings() }
        let row = add(nil, approve)
        onUpdate { row.isHidden = Preferences.settings.launch == .never || !LoginItem.needsApproval }
        addSwitch(
            nil, "Show Starport in the menu bar", get: { Preferences.settings.stayInBackground },
            set: { .stayInBackground(value: $0) })
        addNote("Starport will keep running in the background so you can use your mounted disks in Finder.")

        addSwitch(
            nil, "Keep folders on top", isFirst: true, get: { Preferences.foldersOnTop },
            set: { .foldersOnTop(value: $0) })
        addSwitch(
            nil, "Show hidden files", get: { Preferences.showsHiddenFiles }, set: { .showHiddenFiles(value: $0) })

        if CloudSync.container != nil, !AppContext.isTrial { addCloud() }

        #if MAC_APP_STORE
        let ssh = SettingButton(title: String(localized: "Choose SSH Folder…"), target: nil, action: nil)
        let forget = SettingButton(title: String(localized: "Forget Folder"), target: nil, action: nil)
        let showSSHFolder = { [weak ssh, weak forget] in
            guard let ssh, let forget else { return }
            ssh.toolTip = SandboxAccess.current?.sshDirectory?.path
            forget.isHidden = ssh.toolTip == nil
        }
        showSSHFolder()
        forget.onClick = { _ in
            SandboxAccess.current?.chooseSSHFolder(nil)
            showSSHFolder()
        }
        ssh.onClick = { [weak self] _ in
            guard let window = self?.view.window else { return }
            let panel = NSOpenPanel()
            panel.showsHiddenFiles = true
            panel.canChooseDirectories = true
            panel.canChooseFiles = false
            panel.directoryURL = SandboxAccess.usualSSHFolder
            panel.message = String(localized: "Choose your .ssh folder to use its configuration and keys.")
            panel.beginSheetModal(for: window) { response in
                guard response == .OK, let url = panel.url else { return }
                SandboxAccess.current?.chooseSSHFolder(url)
                showSSHFolder()
            }
        }
        add(nil, NSStackView(views: [ssh, forget]), isFirst: true)
        #endif

        guard let updates else { return }
        addSwitch(
            nil, "Check for updates automatically", isFirst: true, get: { updates.checksAutomatically },
            change: { updates.checksAutomatically = $0 })
        addSwitch(
            nil, "Install updates when I quit", isEnabled: { updates.checksAutomatically },
            get: { updates.installsAutomatically }, change: { updates.installsAutomatically = $0 })
    }

    private func addCloud() {
        // The user may have signed in to iCloud in the meantime.
        activation.observe(NSApplication.didBecomeActiveNotification) { [weak self] _ in self?.update() }
        addSwitch(
            nil, "Sync with iCloud", isFirst: true, get: { CloudSync.isOn }, change: { CloudSync.isOn = $0 })
        addSwitch(
            nil, "Sync passwords with iCloud Keychain", get: { CloudSync.syncsPasswords },
            change: { CloudSync.syncsPasswords = $0 })
        let usual = String(
            localized: "iCloud syncs servers and pinned folders. Password sync requires iCloud Keychain and includes S3 secret keys. SSH keys, passphrases, sudo and vault passwords stay on this device.")
        let note = addNote("Sign in to iCloud in System Settings to start syncing.")
        let problem = note.stringValue
        note.stringValue = usual
        onUpdate { [weak self] in
            Task {
                let text = await CloudSync.needsAccount() ? problem : usual
                guard note.stringValue != text else { return }
                note.stringValue = text
                // As high as what it says now.
                self?.update()
            }
        }
    }
}

final class FilesPane: SettingsPane {
    override func fill() {
        addChoice(
            String(localized: "Double-click a file:"),
            [(ClickAction.open, String(localized: "Open")), (.download, String(localized: "Download"))],
            get: { Preferences.settings.doubleClick }, set: { .doubleClick(value: $0) })
        addApp(
            String(localized: "Text editor:"), suggested: { Editors.suggestedTextEditors },
            usual: { Editors.usualTextEditor },
            get: { Preferences.settings.textEditor }, change: { .textEditor(value: $0) })
        addApp(
            String(localized: "Folder editor:"), suggested: { Editors.folderEditors },
            usual: { Editors.folderEditors.first },
            get: { Preferences.settings.folderEditor }, change: { .folderEditor(value: $0) })
        #if !MAC_APP_STORE
        addApp(
            String(localized: "Terminal:"), suggested: { Terminals.installed }, usual: { Terminals.usual },
            get: { Preferences.settings.terminal }, change: { .terminal(value: $0) })
        #endif

        addChoice(
            String(localized: "When connecting:"), isFirst: true,
            [
                (DriveMode.mount, String(localized: "Mount Server")),
                (.mountAndOpen, String(localized: "Mount and Open in Finder")),
                (.onRequest, String(localized: "Do Nothing")),
            ],
            get: { Preferences.settings.drives }, set: { .drives(value: $0) })

        // Whatever was set by other means has to be in there, too.
        var limits: [UInt64] = [10_000_000, 100_000_000, 1_000_000_000, .max]
        if !limits.contains(Preferences.previewLimit) { limits.append(Preferences.previewLimit) }
        addChoice(
            String(localized: "Quick Look limit:"), isFirst: true,
            limits.sorted().map { (value: $0, title: Self.title(limit: $0)) },
            get: { Preferences.previewLimit }, set: { .previewLimit(value: $0) })
    }

    private static func title(limit: UInt64) -> String {
        guard limit < UInt64(Int64.max) else { return String(localized: "No Limit") }
        return Int64(limit).formatted(.byteCount(style: .file))
    }
}

final class TransfersPane: SettingsPane {
    override func fill() {
        addDownloadFolder()
        addChoice(
            String(localized: "If a file exists:"),
            [
                (ConflictRule.ask, String(localized: "Ask")), (.keepBoth, String(localized: "Keep Both")),
                (.replace, String(localized: "Replace")), (.skip, String(localized: "Skip")),
            ],
            get: { Preferences.settings.conflicts }, set: { .conflicts(value: $0) })

        addSwitch(
            String(localized: "Unfinished transfers:"), "Resume when Starport opens", isFirst: true,
            get: { Preferences.settings.resumeTransfers }, set: { .resumeTransfers(value: $0) })
        addSwitch(
            nil, "Try again when a connection is lost", get: { Preferences.settings.retryTransfers },
            set: { .retryTransfers(value: $0) })
        // The core allows as many as this.
        let counts = (1...20).map { (value: UInt32($0), title: $0.formatted()) }
        addChoice(
            String(localized: "Transfers at once:"), counts, get: { Preferences.settings.maxTransfers },
            set: { .maxTransfers(value: $0) })
        addChoice(
            String(localized: "At once per server:"), counts, get: { Preferences.settings.maxTransfersPerServer },
            set: { .maxTransfersPerServer(value: $0) })

        addChoice(
            String(localized: "Clear finished transfers:"), isFirst: true,
            [
                (ClearRule.never, String(localized: "Never")), (.whenDone, String(localized: "Immediately")),
                (.afterFiveMinutes, String(localized: "After 5 Minutes")),
                (.afterOneHour, String(localized: "After 1 Hour")),
            ],
            get: { Preferences.settings.clearTransfers }, set: { .clearTransfers(value: $0) })
        addChoice(
            String(localized: "Keep finished transfers:"),
            [
                (HistoryRule.untilQuit, String(localized: "Until Starport Quits")),
                (.oneDay, String(localized: "For 1 Day")), (.oneWeek, String(localized: "For 1 Week")),
                (.forever, String(localized: "Forever")),
            ],
            get: { Preferences.settings.transferHistory }, set: { .transferHistory(value: $0) })
        addSwitch(
            nil, "Background notifications", get: { Preferences.settings.notifyWhenDone },
            set: { .notifyWhenDone(value: $0) })
    }

    private func addDownloadFolder() {
        let button = SettingPopUp()
        button.widthAnchor.constraint(lessThanOrEqualToConstant: 300).isActive = true
        func show() {
            let menu = NSMenu()
            let chosen = Preferences.settings.downloadFolder.map { URL(filePath: $0, directoryHint: .isDirectory) }
            for folder in [URL.downloadsDirectory] + (chosen.map { [$0] } ?? []) {
                let title = FileManager.default.displayName(atPath: folder.path)
                let item = menu.addItem(withTitle: title, action: nil, keyEquivalent: "")
                item.image = NSWorkspace.shared.menuIcon(for: folder)
                item.toolTip = folder.path
            }
            menu.addItem(.separator())
            menu.addItem(withTitle: String(localized: "Other…"), action: nil, keyEquivalent: "")
            button.menu = menu
            button.selectItem(at: chosen == nil ? 0 : 1)
        }
        button.onChoose = { [weak self, weak button] index in
            if index == 0 {
                #if MAC_APP_STORE
                SandboxAccess.current?.forget(SandboxAccess.downloads)
                #endif
                Preferences.change(.downloadFolder(value: nil))
            } else if index == (button?.numberOfItems ?? 0) - 1 {
                // Until there is something else to show.
                self?.update()
                self?.choose(nil, in: FileListViewController.downloads) {
                    #if MAC_APP_STORE
                    SandboxAccess.current?.remember([$0], for: SandboxAccess.downloads)
                    #endif
                    Preferences.change(.downloadFolder(value: $0.path))
                }
            }
        }
        onUpdate(show)
        add(String(localized: "Download folder:"), button)
    }
}
