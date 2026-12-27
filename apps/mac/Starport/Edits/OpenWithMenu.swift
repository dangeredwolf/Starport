import AppKit
import UniformTypeIdentifiers

/// Fills the menus "Open With" and "Always Open With" when they are about to be shown.
final class OpenWithMenu: NSObject, NSMenuDelegate {
    private static let once = OpenWithMenu(isPermanent: false)
    private static let always = OpenWithMenu(isPermanent: true)

    private let isPermanent: Bool

    private init(isPermanent: Bool) {
        self.isPermanent = isPermanent
    }

    /// Adds both to a menu. Like in Finder, the second takes the place of the first while the
    /// Option key is held down.
    static func add(to menu: NSMenu) {
        let titles = [(String(localized: "Open With"), once), (String(localized: "Always Open With"), always)]
        for (title, delegate) in titles {
            let item = menu.addItem(withTitle: title, action: nil, keyEquivalent: "")
            item.isAlternate = delegate.isPermanent
            item.keyEquivalentModifierMask = delegate.isPermanent ? .option : []
            let submenu = NSMenu(title: title)
            submenu.delegate = delegate
            item.submenu = submenu
        }
    }

    /// Without this the menu would be filled each time a key is pressed.
    func menuHasKeyEquivalent(
        _ menu: NSMenu, for event: NSEvent, target: AutoreleasingUnsafeMutablePointer<AnyObject?>,
        action: UnsafeMutablePointer<Selector?>
    ) -> Bool { false }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let window = NSApp.target(forAction: #selector(BrowserWindowController.openWith)) as? BrowserWindowController
        fill(menu, for: window?.files.filesToOpen ?? [])
    }

    /// `files` are names.
    func fill(_ menu: NSMenu, for files: [String]) {
        guard let first = files.first else {
            menu.addItem(
                withTitle: String(localized: "No File Selected"), action: nil, keyEquivalent: ""
            ).isEnabled = false
            return
        }
        let chosen = Editors.chosen(for: first)
        // Before a file is here there is no telling what is in it.
        let preferred = Editors.app(for: first, isText: true)
        var apps = Editors.apps(for: first)
        for other in files.dropFirst() where Editors.fileExtension(of: other) != Editors.fileExtension(of: first) {
            let others = Set(Editors.apps(for: other))
            apps.removeAll { !others.contains($0) }
        }
        if isPermanent, chosen != nil {
            add(String(localized: "Default"), app: nil, to: menu)
            menu.addItem(.separator())
        }
        if let preferred {
            let name = Editors.name(of: preferred)
            let item = add(chosen == nil ? String(localized: "\(name) (default)") : name, app: preferred, to: menu)
            if chosen != nil { item.state = .on }
            menu.addItem(.separator())
        }
        for app in apps where app != preferred { add(Editors.name(of: app), app: app, to: menu) }
        if menu.items.last?.isSeparatorItem == false { menu.addItem(.separator()) }
        menu.addItem(
            withTitle: String(localized: "Other…"),
            action: isPermanent
                ? #selector(BrowserWindowController.alwaysOpenWithOther)
                : #selector(BrowserWindowController.openWithOther), keyEquivalent: "")
    }

    @discardableResult
    private func add(_ title: String, app: URL?, to menu: NSMenu) -> NSMenuItem {
        let item = menu.addItem(
            withTitle: title,
            action: isPermanent
                ? #selector(BrowserWindowController.alwaysOpenWith) : #selector(BrowserWindowController.openWith),
            keyEquivalent: "")
        item.representedObject = app
        item.image = app.map(NSWorkspace.shared.menuIcon)
        return item
    }
}
