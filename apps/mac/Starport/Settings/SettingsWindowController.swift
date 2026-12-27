import AppKit
import StarportCore
import UniformTypeIdentifiers

/// The window with everything the user can choose, which takes effect right away.
final class SettingsWindowController: NSWindowController, NSWindowDelegate {
    private let onClose: () -> Void

    init(updates: (any Updating)?, onClose: @escaping () -> Void) {
        self.onClose = onClose
        let tabs = SettingsTabs()
        tabs.tabStyle = .toolbar
        for (pane, symbol) in [
            (GeneralPane(title: String(localized: "General"), updates: updates), "gearshape"),
            (FilesPane(title: String(localized: "Files")), "doc"),
            (TransfersPane(title: String(localized: "Transfers")), "arrow.up.arrow.down.circle"),
        ] as [(SettingsPane, String)] {
            let item = NSTabViewItem(viewController: pane)
            item.label = pane.title ?? ""
            item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
            tabs.addTabViewItem(item)
        }
        let window = NSWindow(contentViewController: tabs)
        window.styleMask = [.titled, .closable]
        window.toolbarStyle = .preference
        window.tabbingMode = .disallowed
        super.init(window: window)
        window.delegate = self
        tabs.fitWindow(animate: false)
        window.center()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func windowWillClose(_ notification: Notification) { onClose() }
}

/// Makes the window as high as what is in it.
private final class SettingsTabs: NSTabViewController {
    override func tabView(_ tabView: NSTabView, didSelect item: NSTabViewItem?) {
        super.tabView(tabView, didSelect: item)
        fitWindow(animate: true)
    }

    func fitWindow(animate: Bool) {
        guard tabViewItems.indices.contains(selectedTabViewItemIndex), let window = view.window,
            let pane = tabViewItems[selectedTabViewItemIndex].viewController
        else { return }
        let size = window.frameRect(forContentRect: NSRect(origin: .zero, size: pane.view.fittingSize)).size
        let origin = NSPoint(x: window.frame.minX, y: window.frame.maxY - size.height)
        window.setFrame(NSRect(origin: origin, size: size), display: true, animate: animate && window.isVisible)
    }
}

/// Labels at the left, and what they are for at the right.
class SettingsPane: NSViewController {
    private let grid = NSGridView()
    /// Each brings one control up to date.
    private var updates: [() -> Void] = []
    private let observers = Observers()

    init(title: String) {
        super.init(nibName: nil, bundle: nil)
        self.title = title
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func fill() {}

    override func loadView() {
        view = NSView()
        grid.rowSpacing = 8
        grid.columnSpacing = 8
        grid.rowAlignment = .firstBaseline
        fill()
        grid.column(at: 0).xPlacement = .trailing
        grid.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(grid)
        // Gives way while the window is on its way to its new size.
        let bottom = grid.bottomAnchor.constraint(equalTo: view.bottomAnchor, constant: -24)
        bottom.priority = .defaultLow
        // The same for all panes, so that nothing jumps sideways between them.
        grid.column(at: 0).width = 150
        NSLayoutConstraint.activate([
            view.widthAnchor.constraint(equalToConstant: 540),
            grid.topAnchor.constraint(equalTo: view.topAnchor, constant: 24),
            grid.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 24),
            grid.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -24),
            bottom,
        ])
        observers.observe(Preferences.didChange) { [weak self] _ in self?.update() }
        update()
    }

    override func viewWillAppear() {
        super.viewWillAppear()
        // Something may have changed elsewhere, such as the apps that are installed.
        update()
    }

    func update() {
        updates.forEach { $0() }
        (parent as? SettingsTabs)?.fitWindow(animate: false)
    }

    func onUpdate(_ update: @escaping () -> Void) { updates.append(update) }

    // MARK: Rows

    /// Without a label, it belongs to what is above. The first of some that belong together has more space.
    @discardableResult
    func add(_ label: String? = nil, _ control: NSView, isFirst: Bool = false) -> NSGridRow {
        let name = label.map { NSTextField(labelWithString: $0) }
        let row = grid.addRow(with: [name ?? NSGridCell.emptyContentView, control])
        if isFirst, grid.numberOfRows > 1 { row.topPadding = 14 }
        if let name { control.setAccessibilityTitleUIElement(name) }
        return row
    }

    @discardableResult
    func addNote(_ text: LocalizedStringResource) -> NSTextField {
        let note = NSTextField(wrappingLabelWithString: String(localized: text))
        note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        note.textColor = .secondaryLabelColor
        note.isSelectable = false
        note.preferredMaxLayoutWidth = 320
        note.widthAnchor.constraint(lessThanOrEqualToConstant: 320).isActive = true
        add(nil, note).topPadding = -4
        return note
    }

    func addSwitch(
        _ label: String? = nil, _ title: LocalizedStringResource, isFirst: Bool = false, get: @escaping () -> Bool,
        set: @escaping (Bool) -> SettingChange
    ) {
        addSwitch(label, title, isFirst: isFirst, get: get) { Preferences.change(set($0)) }
    }

    /// For what is not in our own settings.
    func addSwitch(
        _ label: String? = nil, _ title: LocalizedStringResource, isFirst: Bool = false,
        isEnabled: @escaping () -> Bool = { true }, get: @escaping () -> Bool, change: @escaping (Bool) -> Void
    ) {
        let button = SettingButton(checkboxWithTitle: String(localized: title), target: nil, action: nil)
        button.onClick = { [weak self] in
            change($0.state == .on)
            self?.update()
        }
        onUpdate {
            button.state = get() ? .on : .off
            button.isEnabled = isEnabled()
        }
        add(label, button, isFirst: isFirst)
    }

    @discardableResult
    func addChoice<Value: Equatable>(
        _ label: String, isFirst: Bool = false, _ choices: [(value: Value, title: String)],
        get: @escaping () -> Value, set: @escaping (Value) -> SettingChange
    ) -> NSPopUpButton {
        let button = SettingPopUp()
        button.addItems(withTitles: choices.map(\.title))
        button.onChoose = { Preferences.change(set(choices[$0].value)) }
        onUpdate {
            let value = get()
            button.selectItem(at: choices.firstIndex { $0.value == value } ?? -1)
        }
        add(label, button, isFirst: isFirst)
        return button
    }

    /// Apps are known by their bundle identifiers.
    func addApp(
        _ label: String, isFirst: Bool = false, suggested: @escaping () -> [URL], usual: @escaping () -> URL?,
        get: @escaping () -> String?, change: @escaping (String?) -> SettingChange
    ) {
        let button = SettingPopUp()
        button.widthAnchor.constraint(lessThanOrEqualToConstant: 300).isActive = true
        var apps: [URL?] = []
        func show() {
            let chosen = get().flatMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:))
            let menu = NSMenu()
            let automatic = usual().map { String(localized: "Automatic (\(Editors.name(of: $0)))") }
                ?? String(localized: "Automatic")
            menu.addItem(withTitle: automatic, action: nil, keyEquivalent: "")
            menu.addItem(.separator())
            apps = [nil, nil]
            let others = suggested()
            for app in others + (chosen.map { others.contains($0) ? [] : [$0] } ?? []) {
                let item = menu.addItem(withTitle: Editors.name(of: app), action: nil, keyEquivalent: "")
                item.image = NSWorkspace.shared.menuIcon(for: app)
                apps.append(app)
            }
            menu.addItem(.separator())
            menu.addItem(withTitle: String(localized: "Other…"), action: nil, keyEquivalent: "")
            button.menu = menu
            button.selectItem(at: chosen.flatMap { apps.firstIndex(of: $0) } ?? 0)
        }
        func set(_ app: URL?) {
            Preferences.change(change(app.flatMap { Bundle(url: $0)?.bundleIdentifier }))
        }
        button.onChoose = { [weak self] index in
            guard index >= apps.count else {
                set(apps[index])
                return
            }
            // Until there is something else to show.
            self?.update()
            self?.choose(.application, in: URL(filePath: "/Applications"), set)
        }
        onUpdate(show)
        add(label, button, isFirst: isFirst)
    }

    /// Asks for an app, or for a folder if there is no type.
    func choose(_ type: UTType?, in folder: URL, _ done: @escaping (URL) -> Void) {
        guard let window = view.window else { return }
        let panel = NSOpenPanel()
        panel.directoryURL = folder
        if let type {
            panel.allowedContentTypes = [type]
        } else {
            panel.canChooseFiles = false
            panel.canChooseDirectories = true
            panel.canCreateDirectories = true
        }
        panel.prompt = String(localized: "Choose")
        panel.beginSheetModal(for: window) { response in
            if response == .OK, let url = panel.url { done(url) }
        }
    }
}

final class SettingButton: NSButton {
    var onClick: (NSButton) -> Void = { _ in } {
        didSet {
            target = self
            action = #selector(clicked)
        }
    }

    @objc private func clicked() { onClick(self) }
}

final class SettingPopUp: NSPopUpButton {
    var onChoose: (Int) -> Void = { _ in }

    init() {
        super.init(frame: .zero, pullsDown: false)
        target = self
        action = #selector(chosen)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    @objc private func chosen() { onChoose(indexOfSelectedItem) }
}
