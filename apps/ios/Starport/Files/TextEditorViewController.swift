import StarportCore
import UIKit

final class TextEditorViewController: UIViewController, UITextViewDelegate {
    private let remote: RemoteFile
    private let drafts: Drafts
    private var file: TextFile
    /// When what is shown was changed, if that was before it was opened.
    private let draftDate: Date?
    private(set) var isEdited = false { didSet { if isEdited != oldValue { update() } } }
    private var saving: Task<Bool, Never>?
    private var keeping: Task<Void, Never>?
    private let observers = Observers()

    let textView = UITextView(usingTextLayoutManager: true)
    private lazy var save = UIBarButtonItem(
        primaryAction: UIAction(title: String(localized: "Save")) { [weak self] _ in self?.saveText() })
    private lazy var close = UIBarButtonItem(
        systemItem: .close, primaryAction: UIAction { [weak self] _ in self?.finish() })
    private let spinner = UIActivityIndicatorView(style: .medium)

    /// With a draft, picks up where that ended.
    init(_ remote: RemoteFile, file: TextFile, draft: Draft?, drafts: Drafts) {
        self.remote = remote
        self.drafts = drafts
        self.file = draft?.file ?? file
        draftDate = draft?.date
        super.init(nibName: nil, bundle: nil)
        if let draft { remote.resume(from: draft.version) }
        isEdited = draft != nil
        title = remote.name
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// Full screen, in a navigation bar of its own.
    static func present(_ editor: TextEditorViewController, from controller: UIViewController) {
        let navigation = UINavigationController(rootViewController: editor)
        navigation.modalPresentationStyle = .fullScreen
        editor.remote.editor = navigation
        controller.topmost.present(navigation, animated: true)
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        textView.text = file.text
        textView.delegate = self
        textView.font = UIFontMetrics(forTextStyle: .body).scaledFont(for: .monospacedSystemFont(ofSize: 14, weight: .regular))
        textView.adjustsFontForContentSizeCategory = true
        textView.isFindInteractionEnabled = true
        textView.alwaysBounceVertical = true
        textView.keyboardDismissMode = .interactive
        textView.textContainerInset = UIEdgeInsets(top: 12, left: 8, bottom: 12, right: 8)
        // Files on servers are mostly not prose. "Smart" quotes would break them.
        textView.autocorrectionType = .no
        textView.autocapitalizationType = .none
        textView.spellCheckingType = .no
        textView.smartQuotesType = .no
        textView.smartDashesType = .no
        textView.smartInsertDeleteType = .no
        textView.inlinePredictionType = .no
        if traitCollection.userInterfaceIdiom == .phone { textView.inputAccessoryView = KeyBar(for: textView) }
        textView.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(textView)
        NSLayoutConstraint.activate([
            textView.topAnchor.constraint(equalTo: view.topAnchor),
            textView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            textView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            textView.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])
        observers.observe(UIResponder.keyboardWillChangeFrameNotification) { [weak self] in self?.keyboardMoved($0) }

        navigationItem.leftBarButtonItem = close
        let find = UIAction(
            title: String(localized: "Find"), image: UIImage(systemName: "magnifyingglass")
        ) { [weak self] _ in
            self?.textView.findInteraction?.presentFindNavigator(showingReplace: false)
        }
        navigationItem.rightBarButtonItems = [save, UIBarButtonItem(primaryAction: find).iconOnly]
        navigationItem.style = .editor
        navigationItem.titleMenuProvider = { [weak self] _ in self?.titleMenu }
        observers.observe(UIApplication.didEnterBackgroundNotification) { [weak self] _ in self?.keepDraft() }
        update()
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        guard let draftDate, !isDraftAnnounced else { return }
        isDraftAnnounced = true
        Task {
            let date = draftDate.formatted(date: .abbreviated, time: .shortened)
            let question = Question(
                symbol: "pencil.and.scribble", title: String(localized: "Unsaved changes"),
                message: String(localized: "Your edits from \(date) haven’t uploaded."),
                choices: [
                    .init(title: String(localized: "Keep Editing")),
                    .init(title: String(localized: "Discard Changes"), isDestructive: true),
                ],
                wayOut: String(localized: "Close"))
            guard let answer = await ask(question) else { return }
            switch answer.choice {
            case 0: break
            case 1: revert()
            default: dismiss(animated: true)
            }
        }
    }
    private var isDraftAnnounced = false

    private func keyboardMoved(_ notification: Notification) {
        guard let frame = notification.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect else { return }
        let covered = textView.bounds.maxY - textView.convert(frame, from: nil).minY - view.safeAreaInsets.bottom
        textView.contentInset.bottom = max(0, covered)
        textView.verticalScrollIndicatorInsets.bottom = max(0, covered)
    }

    private var titleMenu: UIMenu {
        let revert = UIAction(
            title: String(localized: "Discard Changes"), image: UIImage(systemName: "arrow.uturn.backward"),
            attributes: isEdited && saving == nil ? .destructive : .disabled
        ) { [weak self] _ in self?.revert() }
        let share = UIAction(
            title: String(localized: "Share…"), image: UIImage(systemName: "square.and.arrow.up")
        ) { [weak self] _ in
            self?.share()
        }
        return UIMenu(children: [share, revert])
    }

    private func update() {
        close.isEnabled = saving == nil
        save.isEnabled = isEdited && saving == nil
        // Swiping down is not an answer to whether to save.
        navigationController?.isModalInPresentation = isEdited
        title = isEdited ? String(localized: "\(remote.name) – Edited") : remote.name
    }

    // MARK: Changing

    func textViewDidChange(_ textView: UITextView) {
        isEdited = true
        keeping?.cancel()
        keeping = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1))
            if !Task.isCancelled { self?.keepDraft() }
        }
    }

    private func keepDraft() {
        guard isEdited else { return }
        file.text = textView.text
        let draft = Draft(
            server: remote.server, path: remote.path.bytes, version: remote.version, file: file, date: .now)
        do { try drafts.keep(draft) } catch { NSLog("Cannot keep a draft: %@", "\(error)") }
    }

    private func forgetDraft(at path: RemotePath) {
        keeping?.cancel()
        drafts.remove(for: path, on: remote.server)
    }

    private func revert() {
        guard saving == nil else { return }
        Task {
            do {
                try await waiting(
                    String(localized: "Opening “\(remote.name)”"), totals: { [remote] in remote.totals }
                ) { [remote] in
                    try await remote.prepare()
                }
                file = TextFile(try Data(contentsOf: remote.local))
                textView.text = file.text
                forgetDraft(at: remote.path)
                isEdited = false
            } catch {
                show(error, String(localized: "Couldn't open the version on the server"))
            }
        }
    }

    // MARK: Saving

    @objc func saveText() {
        Task { await store() }
    }

    @discardableResult
    private func store() async -> Bool {
        if let saving { return await saving.value }
        guard isEdited else { return true }
        let task = Task { await upload() }
        saving = task
        spinner.startAnimating()
        save.customView = spinner
        update()
        let isSaved = await task.value
        saving = nil
        save.customView = nil
        update()
        return isSaved
    }

    private func upload() async -> Bool {
        var snapshot = file
        snapshot.text = textView.text
        if snapshot.data == nil {
            let question = Question(
                symbol: "character.book.closed", title: String(localized: "Save as UTF-8?"),
                message: String(localized: "\(snapshot.encodingName) can’t represent some characters in this file."),
                choices: [.init(title: String(localized: "Save as UTF-8"))])
            guard await ask(question)?.choice != nil else { return false }
            file.useUTF8()
            snapshot.useUTF8()
        }
        let uploadedText = snapshot.text
        guard let data = snapshot.data else { return false }
        let path = remote.path
        // In case this takes longer than the app is allowed to live.
        keepDraft()
        do {
            guard try await save(remote, { try await remote.store(data) }) else { return false }
        } catch {
            show(error, String(localized: "Couldn't save “\(remote.name)”"))
            return false
        }
        // Typing does not have to wait for the server.
        guard textView.text == uploadedText else {
            if remote.path != path { drafts.remove(for: path, on: remote.server) }
            keepDraft()
            return true
        }
        file.text = uploadedText
        forgetDraft(at: path)
        isEdited = false
        return true
    }

    private func finish() {
        guard isEdited || saving != nil else { return dismiss(animated: true) }
        Task {
            let question = Question(
                symbol: "square.and.pencil", title: String(localized: "Save the changes to “\(remote.name)”?"),
                message: String(localized: "They are not on the server yet."),
                choices: [
                    .init(title: String(localized: "Save")),
                    .init(title: String(localized: "Discard Changes"), isDestructive: true),
                ])
            switch await ask(question)?.choice {
            case 0: if await store(), !isEdited { dismiss(animated: true) }
            case 1:
                guard saving == nil else { return }
                forgetDraft(at: remote.path)
                dismiss(animated: true)
            default: break
            }
        }
    }

    private func share() {
        do {
            let staging = try Staging()
            let copy = staging.folder.appending(path: remote.name)
            file.text = textView.text
            try (file.data ?? Data(file.text.utf8)).write(to: copy)
            let sheet = UIActivityViewController(activityItems: [copy], applicationActivities: nil)
            sheet.completionWithItemsHandler = { _, _, _, _ in staging.remove() }
            sheet.popoverPresentationController?.barButtonItem = close
            present(sheet, animated: true)
        } catch {
            show(error, String(localized: "Couldn't share “\(remote.name)”"))
        }
    }

    // MARK: Keyboard

    override var keyCommands: [UIKeyCommand]? {
        [
            UIKeyCommand(
                title: String(localized: "Save"), action: #selector(saveText), input: "s", modifierFlags: .command),
            UIKeyCommand(
                title: String(localized: "Close"), action: #selector(closeEditor), input: "w", modifierFlags: .command),
        ]
    }

    @objc private func closeEditor() { finish() }
}

/// What an iPhone's keyboard hides behind two taps, but which files on servers are full of.
private final class KeyBar: UIInputView {
    private weak var textView: UITextView?

    init(for textView: UITextView) {
        self.textView = textView
        super.init(frame: CGRect(x: 0, y: 0, width: 320, height: 48), inputViewStyle: .keyboard)
        allowsSelfSizing = true
        let row = UIStackView()
        row.spacing = 6
        row.addArrangedSubview(
            key(symbol: "arrow.right.to.line", label: String(localized: "Tab")) { [weak self] in self?.type("\t") })
        row.addArrangedSubview(
            key(symbol: "arrow.left", label: String(localized: "Move left")) { [weak self] in self?.move(by: -1) })
        row.addArrangedSubview(
            key(symbol: "arrow.right", label: String(localized: "Move right")) { [weak self] in self?.move(by: 1) })
        for character in "/-_=\"'#$~|&;:<>{}[]()*\\`".map(String.init) {
            row.addArrangedSubview(key(title: character, label: character) { [weak self] in self?.type(character) })
        }
        let scroll = UIScrollView()
        scroll.showsHorizontalScrollIndicator = false
        let hide = key(
            symbol: "keyboard.chevron.compact.down", label: String(localized: "Hide Keyboard")
        ) { [weak textView] in
            textView?.resignFirstResponder()
        }
        for (part, parent) in [(scroll, self), (hide, self), (row, scroll)] as [(UIView, UIView)] {
            part.translatesAutoresizingMaskIntoConstraints = false
            parent.addSubview(part)
        }
        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: 48),
            scroll.leadingAnchor.constraint(equalTo: safeAreaLayoutGuide.leadingAnchor, constant: 6),
            scroll.trailingAnchor.constraint(equalTo: hide.leadingAnchor, constant: -6),
            scroll.topAnchor.constraint(equalTo: topAnchor),
            scroll.bottomAnchor.constraint(equalTo: bottomAnchor),
            hide.trailingAnchor.constraint(equalTo: safeAreaLayoutGuide.trailingAnchor, constant: -6),
            hide.centerYAnchor.constraint(equalTo: centerYAnchor),
            row.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            row.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            row.centerYAnchor.constraint(equalTo: scroll.frameLayoutGuide.centerYAnchor),
            scroll.contentLayoutGuide.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private func key(
        title: String? = nil, symbol: String? = nil, label: String, action: @escaping () -> Void
    ) -> UIButton {
        var style = UIButton.Configuration.gray()
        style.cornerStyle = .medium
        style.baseForegroundColor = .label
        style.contentInsets = .init(top: 0, leading: 0, bottom: 0, trailing: 0)
        style.image = symbol.flatMap { UIImage(systemName: $0, withConfiguration: UIImage.SymbolConfiguration(scale: .medium)) }
        if let title {
            style.attributedTitle = AttributedString(
                title, attributes: .init([.font: UIFont.monospacedSystemFont(ofSize: 17, weight: .regular)]))
        }
        let button = UIButton(
            configuration: style,
            primaryAction: UIAction { _ in
                UIDevice.current.playInputClick()
                action()
            })
        button.accessibilityLabel = label
        button.widthAnchor.constraint(equalToConstant: 38).isActive = true
        button.heightAnchor.constraint(equalToConstant: 36).isActive = true
        return button
    }

    private func type(_ text: String) { textView?.insertText(text) }

    private func move(by offset: Int) {
        guard let textView, let selection = textView.selectedTextRange,
            let target = textView.position(from: offset < 0 ? selection.start : selection.end, offset: selection.isEmpty ? offset : 0)
        else { return }
        textView.selectedTextRange = textView.textRange(from: target, to: target)
    }
}

extension KeyBar: UIInputViewAudioFeedback {
    var enableInputClicksWhenVisible: Bool { true }
}
