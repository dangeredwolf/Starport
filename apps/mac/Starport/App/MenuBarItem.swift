import AppKit

/// The icon in the menu bar, which stays there without a window.
final class MenuBarItem: NSObject, NSMenuDelegate {
    private let app: AppContext
    private weak var delegate: AppDelegate?
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    /// More than that are easier to find in a window.
    private static let most = 12

    init(app: AppContext, delegate: AppDelegate) {
        self.app = app
        self.delegate = delegate
        super.init()
        item.button?.image = NSImage(
            systemSymbolName: "externaldrive.connected.to.line.below", accessibilityDescription: "Starport")
        let menu = NSMenu()
        menu.delegate = self
        item.menu = menu
    }

    deinit {
        MainActor.assumeIsolated { NSStatusBar.system.removeStatusItem(item) }
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        add(String(localized: "Open Starport"), #selector(open), to: menu)
        menu.addItem(.separator())
        for server in app.servers.servers.prefix(Self.most) {
            let item = add(server.title, #selector(openServer), to: menu)
            item.representedObject = server.id
            item.state = app.connections[server.id]?.isEstablished == true ? .on : .off
        }
        if !app.servers.servers.isEmpty { menu.addItem(.separator()) }
        if let updates = delegate?.updates {
            // The delegate also decides whether it is enabled.
            menu.addItem(withTitle: updates.title, action: #selector(AppDelegate.checkForUpdates), keyEquivalent: "")
        }
        add(String(localized: "Settings…"), #selector(openSettings), to: menu)
        menu.addItem(
            withTitle: String(localized: "Quit Starport"), action: #selector(NSApplication.terminate(_:)),
            keyEquivalent: "")
    }

    @discardableResult
    private func add(_ title: String, _ action: Selector, to menu: NSMenu) -> NSMenuItem {
        let item = menu.addItem(withTitle: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    @objc private func open() { delegate?.bringBack() }
    @objc private func openSettings() { delegate?.showSettings(nil) }

    @objc private func openServer(_ sender: NSMenuItem) {
        guard let id = sender.representedObject as? UUID, let server = app.servers[id] else { return }
        delegate?.bringBack(server)
    }
}
