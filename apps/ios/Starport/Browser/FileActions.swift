import PhotosUI
import StarportCore
import SwiftUI
import UIKit
import UniformTypeIdentifiers

extension FolderViewController: SudoHost {
    var shownConnection: Connection? { browser.connection }

    /// Asks to enter sudo mode. There may not be any particular `task` for it.
    func enterSudo(for task: String? = nil) {
        guard let connection = browser.connection, connection.canElevate else { return }
        Task {
            do {
                _ = try await enterSudo(on: connection, for: task)
                if case .ready = browser.state { browser.refresh() }
            } catch {
                show(error, String(localized: "Couldn't enter sudo mode"))
            }
        }
    }

    /// Asks to enter sudo mode, which this and the folders that lead here then stay in, and returns the
    /// connection of that. Does not ask if that was done already. `connection` is the ordinary one, and
    /// `task` what the user has no permission for, such as “Deleting this”.
    func enterSudo(on connection: Connection, for task: String?) async throws -> Connection {
        // One answer is enough for everything that was refused at the same time.
        if let entering { return try await entering.value }
        if let current = browser.connection, current.ordinary === connection { return current }
        let asking = Task { [self] in
            let prompt = try await connection.prepareSudo()
            guard browser.connection === connection, let answer = await agreement(to: prompt, for: task) else {
                throw CancellationError()
            }
            let elevated = try await connection.elevated(
                prompt, password: answer.password, remember: answer.remember)
            guard browser.enterSudo(elevated) else { throw CancellationError() }
            shareSudo()
            return elevated
        }
        entering = asking
        defer { entering = nil }
        return try await asking.value
    }

    /// The dialog may go away without any of its buttons being pressed, which is not to agree.
    private nonisolated final class Agreement {
        private var answer: CheckedContinuation<(password: String, remember: Bool)?, Never>?

        init(_ answer: CheckedContinuation<(password: String, remember: Bool)?, Never>) { self.answer = answer }

        func give(_ value: (password: String, remember: Bool)?) {
            answer?.resume(returning: value)
            answer = nil
        }

        deinit { give(nil) }
    }

    private func agreement(to prompt: SudoPrompt, for task: String?) async -> (password: String, remember: Bool)? {
        let isPasswordless = prompt.isPasswordless()
        var parts = [
            String(localized: """
            File operations here and in folders you open will have root permissions until you exit sudo mode, or \
            do not use it for \(Int(Browser.sudoLimit / 60)) minutes.
            """),
            isPasswordless
                ? String(localized: "\(prompt.account()) has passwordless sudo enabled.")
                : String(localized: "Enter the password of \(prompt.account())."),
        ]
        if let task { parts.insert(String(localized: "\(task) requires elevated permissions."), at: 0) }
        let alert = UIAlertController(
            title: String(localized: "Enter Sudo Mode?"),
            message: parts.joined(separator: "\n\n"),
            preferredStyle: .alert)
        if !isPasswordless {
            // Sudo asks for the password of whoever is logged in. That cannot be somebody else.
            alert.addTextField {
                $0.accessibilityLabel = String(localized: "User")
                $0.text = prompt.user()
                $0.textColor = .secondaryLabel
                $0.isEnabled = false
            }
            alert.addTextField {
                $0.placeholder = String(localized: "Sudo password")
                $0.isSecureTextEntry = true
                $0.text = prompt.password()
            }
        }
        return await withCheckedContinuation { continuation in
            let agreement = Agreement(continuation)
            for remember in isPasswordless ? [false] : [false, true] {
                let title = remember
                    ? String(localized: "Enter Sudo Mode and Save Password") : String(localized: "Enter Sudo Mode")
                alert.addAction(UIAlertAction(title: title, style: .default) { [weak alert] _ in
                    agreement.give((alert?.textFields?.last?.text ?? "", remember))
                })
            }
            alert.addAction(
                UIAlertAction(title: String(localized: "Cancel"), style: .cancel) { _ in agreement.give(nil) })
            topmost.present(alert, animated: true)
        }
    }

    /// Asks to enter sudo mode for what the server does not permit, and then goes on with that.
    private func follow(_ transfer: Transfer) {
        Task { [weak self] in
            for item in transfer.items { await item.end() }
            guard let self, !transfer.denied.isEmpty, let connection = transfer.connection, connection.canElevate,
                isShowing(connection), topmost.view.window != nil else { return }
            do {
                let elevated = try await enterSudo(on: connection, for: transfer.deniedTask)
                app.transfers.redoDenied(of: transfer, on: elevated)
            } catch {
                show(error, String(localized: "Couldn't enter sudo mode"))
            }
        }
    }

    /// The items together with where they are. Leaves out what is inside of another one, as a search may find
    /// both, and it goes wherever that goes.
    private func located(_ items: [FileItem]) -> [(path: RemotePath, item: FileItem)] {
        let files = items.compactMap { item in path(of: item).map { (path: $0, item: item) } }
        let folders = Set(files.filter(\.item.isFolder).map(\.path))
        guard isSearching, !folders.isEmpty else { return files }
        return files.filter { file in !file.path.ancestry.contains { $0 != file.path && folders.contains($0) } }
    }

    // MARK: Opening

    enum Way { case best, preview, text }

    func open(_ item: FileItem, as way: Way = .best) {
        guard let path = path(of: item), let connection else { return }
        if item.isFolder { return push(path) }
        Task {
            do {
                let isLink = item.kind == .symlink
                if isLink, try await waiting(
                    String(localized: "Opening “\(item.name)”"), for: { try await connection.session.isFolder(path) }
                ) {
                    return push(path)
                }
                try await change(on: connection, String(localized: "Opening “\(item.name)”")) {
                    try await self.show(item, at: path, as: way, over: $0)
                }
            } catch {
                show(error, String(localized: "Couldn't open “\(item.name)”"))
            }
        }
    }

    private func show(_ item: FileItem, at path: RemotePath, as way: Way, over connection: Connection) async throws {
        let remote = try await RemoteFile.beginOpening(path, named: item.name, on: server, in: recent)
        defer { remote.endOpening() }
        use(connection, for: remote)
        guard try await FileViewerController.recover(remote, from: self) else { return }
        let drafts = Drafts(folder: app.draftFolder)
        try await waiting(
            String(localized: "Opening “\(item.name)”"), totals: { remote.totals }
        ) { try await remote.prepare() }
        let size = try FileManager.default.attributesOfItem(atPath: remote.local.path)[.size] as? Int ?? 0
        let isText = switch way {
        case .best:
            if FileOpening.isBetterShown(item.name) || size > TextFile.limit { false } else {
                await TextFiles.looksLikeText(remote.local)
            }
        case .preview: false
        case .text: true
        }
        guard isText else { return FileViewerController.present(remote, from: self) }
        guard size <= TextFile.limit else {
            throw StarportError.Failed(
                kind: .tooLarge, message: String(localized: "It is too large to be edited here."))
        }
        let editor = TextEditorViewController(
            remote, file: TextFile(try Data(contentsOf: remote.local)), draft: drafts.draft(for: remote.path, on: server),
            drafts: drafts)
        TextEditorViewController.present(editor, from: self)
    }

    /// If saving is refused, that is a reason to enter sudo mode as well.
    private func use(_ connection: Connection, for remote: RemoteFile) {
        remote.elevated = connection.ordinary == nil ? nil : connection
        remote.enterSudo = { [weak self] task in
            guard let self, let current = browser.connection, current.ordinary != nil || current.canElevate else {
                return nil
            }
            return try await enterSudo(on: current.ordinary ?? current, for: task)
        }
    }

    func showInfo(_ items: [FileItem]) {
        let files = items.compactMap { item in path(of: item).map { (path: $0, item: item) } }
        guard let connection, !files.isEmpty else { return }
        var view = InfoView(files: files, server: server, session: connection.session)
        if canEditPermissions {
            view.onPermissions = { [weak self] in
                self?.dismiss(animated: true) { self?.changePermissions(of: items) }
            }
        }
        topmost.present(UIHostingController(rootView: view), animated: true)
    }

    func showOriginal(_ item: FileItem) {
        guard item.kind == .symlink, let path = path(of: item), let connection,
            connection.session.supportsSymlinks()
        else { return }
        let start = folder
        Task {
            do {
                var target = path
                try await change(on: connection, String(localized: "Following “\(item.name)”")) { resolvedConnection in
                    target = try await waiting(String(localized: "Following “\(item.name)”")) {
                        try await resolvedConnection.session.resolve(path)
                    }
                }
                guard folder == start else { return }
                reveal(target.parent(), select: target.name())
            } catch {
                show(error, String(localized: "Couldn't show the original of “\(item.name)”"))
            }
        }
    }

    /// Copies an address where anyone can download the file for this many hours.
    func copyLink(to item: FileItem, hours: Int) {
        guard let path = path(of: item), let connection else { return }
        Task {
            do {
                UIPasteboard.general.string = try await waiting(String(localized: "Creating a link to “\(item.name)”")) {
                    try await connection.session.link(to: path, hours: hours)
                }
            } catch {
                show(error, String(localized: "Couldn't create a link to “\(item.name)”"))
            }
        }
    }

    /// Closing what shows them ends the calculation.
    func calculateHashes(of items: [FileItem], _ algorithm: HashAlgorithm) {
        guard let connection, !items.isEmpty else { return }
        let what = Words.nameOrCount(items.map(\.name))
        let view = HashView(
            title: String(localized: "\(hashName(algorithm: algorithm)) of \(what)"),
            hashing: connection.session.hashing(paths: items.compactMap(path), algorithm: algorithm))
        topmost.present(UIHostingController(rootView: view), animated: true)
    }

    func setPinned(_ folder: RemotePath, _ isPinned: Bool) {
        guard isPinned else { return app.servers.unpin([folder], on: server.id) }
        do {
            try app.servers.pin([folder], on: server)
        } catch {
            show(error, String(localized: "Couldn't save the server"))
        }
    }

    // MARK: Changing

    func newFolder() {
        guard let connection, let folder, canAdd else { return }
        NamePrompt.newFolder.ask(in: self) { [weak self] name in
            guard let self else { return }
            do {
                let path = folder.child(name: name)
                try await change(
                    on: connection, String(localized: "Creating “\(path.text)”")
                ) { try await $0.session.makeFolder(path) }
                browser.refresh(select: name)
                current(connection).changed(folder)
            } catch {
                show(error, String(localized: "Couldn't create the folder"))
            }
        }
    }

    func newSymlink() {
        guard let connection, let folder, canAdd, connection.session.supportsSymlinks() else { return }
        let alert = UIAlertController(
            title: String(localized: "New Symbolic Link"),
            message: String(localized: "Relative paths start in this folder."),
            preferredStyle: .alert)
        let create = UIAlertAction(title: String(localized: "Create"), style: .default) { [weak alert, weak self] _ in
            guard let fields = alert?.textFields, let name = NamePrompt.raw(fields[0].text ?? ""),
                let target = fields[1].text, !target.isEmpty else { return }
            Task {
                guard let self else { return }
                do {
                    let path = folder.child(name: name)
                    try await self.change(on: connection, String(localized: "Creating “\(path.text)”")) {
                        try await $0.session.symlink(path, target: target)
                    }
                    self.current(connection).changed(folder)
                    if self.folder == folder { self.browser.refresh(select: name) }
                } catch {
                    self.show(error, String(localized: "Couldn't create the symbolic link"))
                }
            }
        }
        create.isEnabled = false
        for label in [String(localized: "Name"), String(localized: "Target path")] {
            alert.addTextField { field in
                field.placeholder = label
                field.autocapitalizationType = .none
                field.autocorrectionType = .no
                field.smartQuotesType = .no
                field.smartDashesType = .no
                field.addAction(
                    UIAction { [weak alert] _ in
                        guard let fields = alert?.textFields, fields.count == 2 else { return }
                        create.isEnabled = NamePrompt.raw(fields[0].text ?? "") != nil && fields[1].text?.isEmpty == false
                    }, for: .editingChanged)
            }
        }
        alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
        alert.addAction(create)
        alert.preferredAction = create
        topmost.present(alert, animated: true)
    }

    func newVault() {
        guard let connection, let folder, canAdd else { return }
        let alert = UIAlertController(
            title: String(localized: "New Vault"),
            message: String(localized: """
                Everything in it is encrypted on this device, including names. Cryptomator can open it as well. \
                Without the password, nobody can recover the files.
                """),
            preferredStyle: .alert)
        let create = { [weak alert, weak self] (remember: Bool) in
            guard let fields = alert?.textFields, let name = NamePrompt.raw(fields[0].text ?? ""),
                let password = fields[1].text else { return }
            Task {
                guard let self else { return }
                do {
                    let path = folder.child(name: name)
                    try await self.change(on: connection, String(localized: "Creating “\(path.text)”")) {
                        try await $0.session.createVault(path, password: password, remember: remember)
                    }
                    self.current(connection).changed(folder)
                    if self.folder == folder { self.browser.refresh(select: name) }
                } catch {
                    self.show(error, String(localized: "Couldn't create the vault"))
                }
            }
        }
        let actions = [
            (String(localized: "Create and Remember Password"), true), (String(localized: "Create"), false),
        ].map { title, remember in
            UIAlertAction(title: title, style: .default) { _ in create(remember) }
        }
        for action in actions { action.isEnabled = false }
        for (label, isSecret) in [
            (String(localized: "Name"), false), (String(localized: "Password"), true),
            (String(localized: "Repeat password"), true),
        ] {
            alert.addTextField { field in
                field.placeholder = label
                field.isSecureTextEntry = isSecret
                field.autocapitalizationType = .none
                field.autocorrectionType = .no
                field.smartQuotesType = .no
                field.smartDashesType = .no
                field.addAction(
                    UIAction { [weak alert] _ in
                        guard let fields = alert?.textFields, fields.count == 3 else { return }
                        let isComplete = NamePrompt.raw(fields[0].text ?? "") != nil
                            && (fields[1].text ?? "").count >= 8 && fields[1].text == fields[2].text
                        for action in actions { action.isEnabled = isComplete }
                    }, for: .editingChanged)
            }
        }
        for action in actions { alert.addAction(action) }
        alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
        topmost.present(alert, animated: true)
    }

    func newTextFile() {
        guard let connection, let folder, canAdd else { return }
        NamePrompt(
            title: String(localized: "New Text File"), action: String(localized: "Create"),
            name: String(localized: "untitled.txt")
        ).ask(in: self) { [weak self] name in
            guard let self else { return }
            do {
                let path = folder.child(name: name)
                let remote = try RemoteFile(path, named: path.displayName, on: server, app: app)
                try remote.beginOpening()
                defer { remote.endOpening() }
                // On the server from the start, like everything else that is shown here.
                try await change(on: connection, String(localized: "Creating “\(path.text)”")) {
                    self.use($0, for: remote)
                    try await self.waiting(
                        String(localized: "Creating “\(remote.name)”")
                    ) { try await remote.create(Data()) }
                }
                recent.remember(remote)
                let drafts = Drafts(folder: app.draftFolder)
                TextEditorViewController.present(
                    TextEditorViewController(remote, file: .empty, draft: nil, drafts: drafts), from: self)
            } catch {
                show(error, String(localized: "Couldn't create the file"))
            }
        }
    }

    func rename(_ item: FileItem) {
        guard let connection, canChange([item]), let old = path(of: item) else { return }
        let folder = old.parent()
        let prompt = NamePrompt(
            title: String(localized: "Rename"), action: String(localized: "Rename"), name: item.name,
            selectsStem: !item.isFolder)
        prompt.ask(in: self) { [weak self] name in
            // As it was shown, which is not always how the server spells it.
            guard name != NamePrompt.raw(item.name) else { return }
            let new = folder.child(name: name)
            guard let self else { return }
            do {
                try await change(on: connection, String(localized: "Renaming “\(old.text)” to “\(new.displayName)”")) {
                    try await $0.session.rename(old, item.kind, to: new)
                }
                setEditing(false, animated: true)
                current(connection).moved(old, to: new, isFolder: item.isFolder)
                current(connection).changed(folder)
            } catch {
                show(error, String(localized: "Couldn't rename “\(item.name)”"))
            }
        }
    }

    func changePermissions(of items: [FileItem]) {
        guard let connection, canEditPermissions, !items.isEmpty else { return }
        let paths = items.compactMap(path)
        let what = Words.nameOrCount(items.map(\.name))
        let failure = String(localized: "Couldn't change the permissions of \(what)")
        Task {
            do {
                let modes = try await waiting(String(localized: "Reading the permissions of \(what)")) {
                    try await connection.session.modes(of: paths)
                }
                let view = PermissionsView(
                    title: String(localized: "Permissions of \(what)"), edit: modes
                ) { [weak self] edit in
                    guard let self else { return }
                    topmost.dismiss(animated: true) {
                        self.setPermissions(of: paths, to: edit, on: connection, failure: failure)
                    }
                }
                topmost.present(UIHostingController(rootView: view), animated: true)
            } catch {
                show(error, failure)
            }
        }
    }

    private func setPermissions(
        of paths: [RemotePath], to edit: ModeEdit, on connection: Connection, failure: String
    ) {
        setEditing(false, animated: true)
        Task {
            let what = Words.nameOrCount(paths.map(\.text))
            do {
                try await change(
                    on: connection, String(localized: "Changing the permissions of \(what)")
                ) { connection in
                    try await self.waiting(String(localized: "Changing permissions")) {
                        try await connection.session.setModes(of: paths, to: edit)
                    }
                }
            } catch {
                show(error, failure)
            }
            // Some may have changed even if others couldn't.
            Set(paths.map { $0.parent() }).forEach(current(connection).changed)
        }
    }

    func delete(_ items: [FileItem]) {
        guard let connection, canChange(items), !items.isEmpty else { return }
        let files = located(items)
        let items = files.map(\.item)
        let alert = UIAlertController(
            title: String(localized: "Delete \(Words.nameOrCount(items.map(\.name))) from “\(server.title)”?"),
            message: items.contains(where: \.isFolder)
                ? String(localized: "Folder contents will also be deleted. This cannot be undone.")
                : String(localized: "This cannot be undone."), preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: String(localized: "Cancel"), style: .cancel))
        alert.addAction(
            UIAlertAction(title: String(localized: "Delete"), style: .destructive) { [weak self, app] _ in
                self?.setEditing(false, animated: true)
                files.forEach { connection.gone($0.path) }
                let transfer = app.transfers.delete(files, on: connection)
                self?.follow(transfer)
            })
        topmost.present(alert, animated: true)
    }

    func move(_ items: [FileItem]) {
        guard let folder, canChange(items), !items.isEmpty else { return }
        let files = located(items)
        let purpose = FolderPickerViewController.Purpose(
            action: String(localized: "Move Here"),
            isAllowed: { target in
                !files.contains { $0.path.parent() == target || target.isInside($0.path) }
            },
            onPick: { [weak self] target, connection in
                self?.dismiss(animated: true)
                self?.move(files, to: target, of: self?.connection ?? connection)
            }, onCancel: { [weak self] in self?.dismiss(animated: true) })
        let picker = FolderPickerViewController.stack(app: app, server: server, folder: folder, purpose: purpose)
        topmost.present(picker, animated: true)
    }

    func move(_ files: [(path: RemotePath, item: FileItem)], to target: RemotePath, of connection: Connection) {
        setEditing(false, animated: true)
        Task {
            do {
                try await moveWithinServer(files, to: target, of: connection)
            } catch {
                show(error, String(localized: "Some files couldn't be moved"))
            }
        }
    }

    // MARK: To another server

    var otherServers: [SavedServer] { app.servers.servers.filter { $0.id != server.id } }

    /// Asks where to, and whether the originals are to stay.
    func copyToServer(_ items: [FileItem]) {
        guard let connection, !items.isEmpty, !otherServers.isEmpty else { return }
        let files = located(items)
        func copy(isMove: Bool) -> (RemotePath, Connection) -> Void {
            { [weak self] target, other in
                self?.dismiss(animated: true)
                self?.setEditing(false, animated: true)
                self?.app.transfers.copy(files, from: connection, to: target, on: other, isMove: isMove)
            }
        }
        let cancel = { [weak self] () -> Void in self?.dismiss(animated: true) }
        var purpose = FolderPickerViewController.Purpose(
            action: String(localized: "Copy Here"), onPick: copy(isMove: false), onCancel: cancel)
        if canChange(items) { purpose.other = (String(localized: "Move Here"), copy(isMove: true)) }
        let navigation = UINavigationController()
        let servers = ServerPickerViewController(
            otherServers, title: String(localized: "Copy to Server")
        ) { [app, weak navigation] in
            let picker = FolderPickerViewController(app: app, server: $0, folder: nil, purpose: purpose)
            navigation?.pushViewController(picker, animated: true)
        }
        servers.navigationItem.rightBarButtonItem = UIBarButtonItem(
            systemItem: .cancel, primaryAction: UIAction { _ in cancel() })
        navigation.viewControllers = [servers]
        topmost.present(navigation, animated: true)
    }

    // MARK: From the server

    /// To where the Files app shows it, under “On My iPhone”.
    func download(_ items: [FileItem]) {
        guard let connection else { return }
        let files = located(items)
        guard !files.isEmpty else { return }
        setEditing(false, animated: true)
        follow(app.transfers.download(files, from: connection, to: .documentsDirectory, existing: .keepBoth))
    }

    func share(_ items: [FileItem], from button: UIBarButtonItem?) {
        guard let connection, !items.isEmpty else { return }
        let files = located(items)
        let items = files.map(\.item)
        Task {
            do {
                let names = Words.nameOrCount(items.map(\.name))
                let title = String(localized: "Preparing \(names)")
                var saved: [URL] = []
                var staging: Staging?
                let what = String(localized: "Downloading \(names)")
                try await change(on: connection, what) { connection in
                    let place = try Staging()
                    let transfer = Transfer(.download, connection: connection, place: "")
                    try await self.waiting(title, totals: { transfer.measure(); return transfer.progress.totals }) {
                        // What a search has found may have the same name as something else.
                        var names: Set<String> = []
                        for (path, item) in files {
                            var folder = place.folder
                            if !names.insert(item.name.lowercased()).inserted {
                                folder.append(path: UUID().uuidString)
                                try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
                            }
                            transfer.download(path, item, to: folder.appending(path: item.name), existing: .fail)
                        }
                        try await withTaskCancellationHandler {
                            for item in transfer.items {
                                await item.end()
                                if let error = item.error {
                                    transfer.cancel()
                                    throw error
                                }
                            }
                        } onCancel: {
                            Task { @MainActor in transfer.cancel() }
                        }
                    }
                    (saved, staging) = (transfer.savedFiles, place)
                }
                let sheet = UIActivityViewController(activityItems: saved, applicationActivities: nil)
                sheet.completionWithItemsHandler = { [self, staging] _, isDone, _, _ in
                    staging?.remove()
                    if isDone { setEditing(false, animated: true) }
                }
                if let button {
                    sheet.popoverPresentationController?.barButtonItem = button
                } else {
                    let row = source.indexPath(for: RowID(items[0])).flatMap(collectionView.cellForItem)
                    sheet.popoverPresentationController?.sourceView = row ?? view
                }
                topmost.present(sheet, animated: true)
            } catch {
                show(error, String(localized: "Couldn't get the files from the server"))
            }
        }
    }

    // MARK: To the server

    func uploadFiles() {
        guard canAdd else { return }
        // Not as copies, as that does not work for folders.
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.item, .folder])
        picker.allowsMultipleSelection = true
        picker.delegate = self
        topmost.present(picker, animated: true)
    }

    func uploadPhotos() {
        guard canAdd else { return }
        var configuration = PHPickerConfiguration()
        configuration.selectionLimit = 0
        // As they are, not as some other app might prefer them.
        configuration.preferredAssetRepresentationMode = .current
        let picker = PHPickerViewController(configuration: configuration)
        picker.delegate = self
        topmost.present(picker, animated: true)
    }

    func upload(_ files: [URL], to folder: RemotePath? = nil) {
        collect(files.count, to: folder) { staging, index in try await staging.take(files[index]) }
    }

    func upload(_ providers: [NSItemProvider], to folder: RemotePath? = nil) {
        collect(providers.count, to: folder) { staging, index in try await staging.take(providers[index]) }
    }

    /// Gets hold of everything first, as the other app may not be there for long.
    private func collect(
        _ count: Int, to folder: RemotePath?, _ take: @escaping (Staging, Int) async throws -> URL
    ) {
        guard let connection, let folder = folder ?? self.folder, count > 0 else { return }
        Task {
            do {
                let staging = try Staging(forTransfer: true)
                let files = try await waiting(String(localized: "Getting the files ready")) {
                    var files: [URL] = []
                    for index in 0..<count {
                        try Task.checkCancellation()
                        files.append(try await take(staging, index))
                    }
                    return files
                }
                follow(app.transfers.upload(files, to: folder, on: connection, baggage: [staging]))
            } catch {
                show(error, String(localized: "Couldn't read the files"))
            }
        }
    }
}

extension FolderViewController: UIDocumentPickerDelegate, PHPickerViewControllerDelegate {
    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) { upload(urls) }

    func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
        picker.dismiss(animated: true)
        upload(results.map(\.itemProvider))
    }
}

// MARK: - Drag and drop

/// What is being dragged, for this app only.
private struct Dragged {
    let path: RemotePath
    let item: FileItem
    let connection: Connection
}

/// Files dragged out together, which then show as one transfer.
private final class DragBatch {
    var transfer: Transfer?
}

extension FolderViewController: UICollectionViewDragDelegate, UICollectionViewDropDelegate {
    func collectionView(
        _ collectionView: UICollectionView, itemsForBeginning session: any UIDragSession, at indexPath: IndexPath
    ) -> [UIDragItem] {
        session.localContext = DragBatch()
        return dragItems(at: indexPath, in: session)
    }

    func collectionView(
        _ collectionView: UICollectionView, itemsForAddingTo session: any UIDragSession, at indexPath: IndexPath,
        point: CGPoint
    ) -> [UIDragItem] { dragItems(at: indexPath, in: session) }

    private func dragItems(at index: IndexPath, in session: any UIDragSession) -> [UIDragItem] {
        guard let connection, let item = source.itemIdentifier(for: index).flatMap({ shown[$0] }),
            let path = path(of: item)
        else { return [] }
        let known = session.items.contains {
            ($0.localObject as? Dragged).map { $0.path == path && $0.item.kind == item.kind } == true
        }
        guard !known else { return [] }
        let type: UTType = item.isFolder ? .folder : UTType(filenameExtension: item.fileExtension) ?? .data
        let provider = NSItemProvider()
        provider.suggestedName = item.name
        let batch = session.localContext as? DragBatch ?? DragBatch()
        provider.registerFileRepresentation(
            forTypeIdentifier: (type.isDynamic ? .data : type).identifier, visibility: .all
        ) { [app] done in
            let progress = Progress(totalUnitCount: 1)
            Task { @MainActor in
                do {
                    let staging = try Staging()
                    let transfer = batch.transfer ?? app.transfers.begin(
                        .download, connection: connection, place: String(localized: "another app"),
                        endsWithApp: true)
                    batch.transfer = transfer
                    let target = staging.folder.appending(path: item.name)
                    let download = app.transfers.add(path, item, to: target, existing: .fail, transfer: transfer)
                    await download.end()
                    if let error = download.error { throw error }
                    done(target, false, nil)
                    // The other app has its own copy by the time this returns.
                    staging.remove()
                } catch {
                    done(nil, false, error)
                }
                progress.completedUnitCount = 1
            }
            return progress
        }
        let dragged = UIDragItem(itemProvider: provider)
        dragged.localObject = Dragged(path: path, item: item, connection: connection)
        return [dragged]
    }

    /// Things go into folders, not between files, as their order is not up to the user.
    private func dropFolder(at index: IndexPath?) -> RemotePath? {
        let item = index.flatMap(source.itemIdentifier).flatMap { shown[$0] }
        // While searching, there is no telling where anything else would go.
        return item?.isFolder == true ? item.flatMap(path) : isSearching ? nil : folder
    }

    private func dragged(_ session: any UIDropSession) -> [Dragged] {
        session.localDragSession?.items.compactMap { $0.localObject as? Dragged } ?? []
    }

    /// What is to be moved within the server. Nothing if anything else is dragged along, which would be left out.
    private func moved(_ session: any UIDropSession) -> [Dragged]? {
        let dragged = dragged(session)
        let isOurs = dragged.allSatisfy { $0.connection.server.isSameConnection(as: server) }
        return dragged.isEmpty || dragged.count != session.items.count || !isOurs ? nil : dragged
    }

    /// What comes from other servers, and does not need to be kept on this device on its way.
    private func copied(_ session: any UIDropSession) -> [Dragged]? {
        let dragged = dragged(session)
        let isTheirs = dragged.allSatisfy { !$0.connection.server.isSameConnection(as: server) }
        return dragged.isEmpty || dragged.count != session.items.count || !isTheirs ? nil : dragged
    }

    private func copy(_ dragged: [Dragged], to target: RemotePath, on connection: Connection) {
        // Things can be added to a drag in other windows.
        let origins = Dictionary(grouping: dragged) { ObjectIdentifier($0.connection) }
        for files in origins.values {
            app.transfers.copy(
                files.map { ($0.path, $0.item) }, from: files[0].connection, to: target, on: connection)
        }
    }

    func collectionView(
        _ collectionView: UICollectionView, dropSessionDidUpdate session: any UIDropSession,
        withDestinationIndexPath index: IndexPath?
    ) -> UICollectionViewDropProposal {
        guard let connection, let target = dropFolder(at: index), !connection.isTopList(target),
            folder.map(connection.isTopList) == false
        else {
            // The list of buckets or shares takes nothing, but those do.
            guard connection != nil, let target = dropFolder(at: index), target != folder else {
                return UICollectionViewDropProposal(operation: .forbidden)
            }
            return UICollectionViewDropProposal(
                operation: moved(session) == nil ? .copy : .forbidden, intent: .insertIntoDestinationIndexPath)
        }
        let intent: UICollectionViewDropProposal.Intent = target == folder ? .unspecified : .insertIntoDestinationIndexPath
        guard let dragged = moved(session) else {
            return UICollectionViewDropProposal(operation: .copy, intent: intent)
        }
        let isPossible = dragged.allSatisfy { $0.path.parent() != target && !target.isInside($0.path) }
        return UICollectionViewDropProposal(operation: isPossible ? .move : .cancel, intent: intent)
    }

    func collectionView(
        _ collectionView: UICollectionView, performDropWith coordinator: any UICollectionViewDropCoordinator
    ) {
        guard let connection, let target = dropFolder(at: coordinator.destinationIndexPath) else { return }
        if let dragged = moved(coordinator.session) {
            move(dragged.map { ($0.path, $0.item) }, to: target, of: connection)
        } else if let dragged = copied(coordinator.session) {
            copy(dragged, to: target, on: connection)
        } else {
            upload(coordinator.items.map(\.dragItem.itemProvider), to: target)
        }
    }
}
