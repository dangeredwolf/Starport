import AppKit
import StarportCore

enum MainMenu {
    private typealias Window = BrowserWindowController

    static func make() -> NSMenu {
        let main = NSMenu()
        for menu in [app(), file(), edit(), view(), go(), window(), help()] {
            let item = NSMenuItem(title: menu.title, action: nil, keyEquivalent: "")
            item.submenu = menu
            main.addItem(item)
        }
        return main
    }

    private static func app() -> NSMenu {
        let menu = NSMenu(title: "Starport")
        menu.add("About Starport", #selector(NSApplication.orderFrontStandardAboutPanel(_:)))
        #if !MAC_APP_STORE
        if Updates.areAvailable { menu.add("Check for Updates…", #selector(AppDelegate.checkForUpdates)) }
        #endif
        menu.addItem(.separator())
        menu.add("Settings…", #selector(AppDelegate.showSettings), ",")
        menu.addItem(.separator())
        let services = menu.add("Services", nil)
        services.submenu = NSMenu(title: String(localized: "Services"))
        NSApp.servicesMenu = services.submenu
        menu.addItem(.separator())
        menu.add("Hide Starport", #selector(NSApplication.hide(_:)), "h")
        menu.add("Hide Others", #selector(NSApplication.hideOtherApplications(_:)), "h", [.command, .option])
        menu.add("Show All", #selector(NSApplication.unhideAllApplications(_:)))
        menu.addItem(.separator())
        menu.add("Quit Starport", #selector(NSApplication.terminate(_:)), "q")
        return menu
    }

    private static func file() -> NSMenu {
        let menu = NSMenu(title: String(localized: "File"))
        menu.add("New Window", #selector(AppDelegate.newWindow), "n")
        menu.add("New Tab", #selector(NSResponder.newWindowForTab(_:)), "t")
        menu.add("New Folder", #selector(Window.newFolder), "n", [.command, .shift])
        menu.add("New Symbolic Link…", #selector(Window.newSymlink))
        menu.add("New Vault…", #selector(Window.newVault))
        menu.add("Lock Vault", #selector(Window.lockVault))
        menu.addItem(.separator())
        menu.add("Connect to Server…", #selector(Window.connectToServer), "k")
        menu.add("Import Bookmarks…", #selector(Window.importBookmarks))
        menu.add("New SSH Tunnel…", #selector(Window.newTunnel))
        menu.add(Terminals.actionTitle, #selector(Window.openShell))
        menu.add("Enter Sudo Mode…", #selector(Window.toggleSudo))
        menu.add("Disconnect", #selector(Window.disconnect), "e")
        menu.addItem(.separator())
        menu.add("Open", #selector(Window.openSelection), "o")
        OpenWithMenu.add(to: menu)
        menu.add("Open in Editor", #selector(Window.openInFolderEditor), "o", [.command, .shift])
        menu.add("Quick Look", #selector(Window.previewSelection), "y")
        menu.add("Show Original", #selector(Window.showOriginal))
        menu.add("Show in Enclosing Folder", #selector(Window.showEnclosing))
        menu.add("Show in Finder", #selector(Window.showInFinder), "r", [.command, .shift])
        menu.add("Pin to Sidebar", #selector(Window.togglePin), "t", [.command, .control])
        menu.addItem(.separator())
        menu.add("Upload…", #selector(Window.upload), "u")
        menu.add("Download", #selector(Window.download), "d")
        menu.add("Download To…", #selector(Window.downloadTo), "d", [.command, .shift])
        menu.add("Synchronize…", #selector(Window.synchronize))
        menu.addItem(.separator())
        menu.add("Rename", #selector(Window.renameSelection))
        menu.add("Permissions…", #selector(Window.editPermissions))
        addHashes(to: menu)
        menu.add("Delete…", #selector(Window.deleteSelection), "\u{8}")
        menu.addItem(.separator())
        menu.add("Close", #selector(NSWindow.performClose(_:)), "w")
        return menu
    }

    private static func edit() -> NSMenu {
        let menu = NSMenu(title: String(localized: "Edit"))
        menu.add("Undo", Selector(("undo:")), "z")
        menu.add("Redo", Selector(("redo:")), "z", [.command, .shift])
        menu.addItem(.separator())
        menu.add("Cut", #selector(NSText.cut(_:)), "x")
        menu.add("Copy", #selector(NSText.copy(_:)), "c")
        menu.add("Copy Path", #selector(Window.copyPath), "c", [.command, .option])
        addLinks(to: menu)
        menu.add("Paste", #selector(NSText.paste(_:)), "v")
        menu.add("Select All", #selector(NSText.selectAll(_:)), "a")
        menu.addItem(.separator())
        menu.add("Search", #selector(Window.focusSearch), "f")
        return menu
    }

    private static func view() -> NSMenu {
        let menu = NSMenu(title: String(localized: "View"))
        menu.add("Refresh", #selector(Window.refresh), "r")
        menu.add("Stop", #selector(Window.stopLoading), ".")
        menu.addItem(.separator())
        menu.add("Show Hidden Files", #selector(Window.toggleHiddenFiles), ".", [.command, .shift])
        menu.add("Keep Folders on Top", #selector(Window.toggleFoldersOnTop))
        menu.addItem(.separator())
        menu.add("Transfers", #selector(Window.showTransfers), "j")
        menu.addItem(.separator())
        menu.add("Show Sidebar", #selector(NSSplitViewController.toggleSidebar(_:)), "s", [.command, .control])
        menu.add("Enter Full Screen", #selector(NSWindow.toggleFullScreen(_:)), "f", [.command, .control])
        return menu
    }

    private static func go() -> NSMenu {
        let menu = NSMenu(title: String(localized: "Go"))
        menu.add("Back", #selector(Window.goBack), "[")
        menu.add("Forward", #selector(Window.goForward), "]")
        menu.add("Enclosing Folder", #selector(Window.goUp), String(UnicodeScalar(NSUpArrowFunctionKey)!))
        menu.addItem(.separator())
        menu.add("Home", #selector(Window.goHome), "h", [.command, .shift])
        menu.add("Go to Folder…", #selector(Window.goToFolder), "g", [.command, .shift])
        return menu
    }

    private static func window() -> NSMenu {
        let menu = NSMenu(title: String(localized: "Window"))
        menu.add("Minimize", #selector(NSWindow.performMiniaturize(_:)), "m")
        menu.add("Zoom", #selector(NSWindow.performZoom(_:)))
        menu.addItem(.separator())
        menu.add("Bring All to Front", #selector(NSApplication.arrangeInFront(_:)))
        NSApp.windowsMenu = menu
        return menu
    }

    private static func help() -> NSMenu {
        let menu = NSMenu(title: String(localized: "Help"))
        NSApp.helpMenu = menu
        return menu
    }

    /// The tag is for how many hours a link works.
    private static func addLinks(to menu: NSMenu) {
        let links = NSMenu(title: String(localized: "Copy Link"))
        links.add("Valid for 1 Hour", #selector(Window.copyLink)).tag = 1
        links.add("Valid for 1 Day", #selector(Window.copyLink)).tag = 24
        links.add("Valid for 7 Days", #selector(Window.copyLink)).tag = 7 * 24
        let item = menu.add("Copy Link", nil)
        item.submenu = links
        // Afterwards, as a submenu brings an action of its own.
        item.action = #selector(Window.showLinks)
    }

    /// The tag is which algorithm it is, counted from 0.
    private static func addHashes(to menu: NSMenu) {
        let hashes = NSMenu(title: String(localized: "Calculate Hash"))
        for (index, algorithm) in hashAlgorithms().enumerated() {
            hashes.addItem(
                withTitle: hashName(algorithm: algorithm), action: #selector(Window.calculateHashes), keyEquivalent: ""
            ).tag = index
        }
        let item = menu.add("Calculate Hash", nil)
        item.submenu = hashes
        // Afterwards, as a submenu brings an action of its own.
        item.action = #selector(Window.showHashes)
    }

    static func fileContextMenu() -> NSMenu {
        let menu = NSMenu()
        menu.add("Refresh", #selector(Window.refresh))
        menu.addItem(.separator())
        menu.add("New Folder", #selector(Window.newFolder))
        menu.add("New Symbolic Link…", #selector(Window.newSymlink))
        menu.add("New Vault…", #selector(Window.newVault))
        menu.addItem(.separator())
        menu.add("Open", #selector(Window.openSelection))
        menu.add("Quick Look", #selector(Window.previewSelection))
        OpenWithMenu.add(to: menu)
        menu.add("Open in Editor", #selector(Window.openInFolderEditor))
        menu.add("Show Original", #selector(Window.showOriginal))
        menu.add("Show in Enclosing Folder", #selector(Window.showEnclosing))
        menu.addItem(.separator())
        menu.add("Rename", #selector(Window.renameSelection))
        menu.add("Permissions…", #selector(Window.editPermissions))
        menu.addItem(.separator())
        menu.add("Download", #selector(Window.download))
        menu.add("Download To…", #selector(Window.downloadTo))
        menu.add("Upload…", #selector(Window.upload))
        menu.add("Synchronize…", #selector(Window.synchronize))
        menu.addItem(.separator())
        menu.add("Delete…", #selector(Window.deleteSelection))
        menu.addItem(.separator())
        menu.add("Copy Path", #selector(Window.copyPath))
        addLinks(to: menu)
        addHashes(to: menu)
        menu.add("Show in Finder", #selector(Window.showInFinder))
        menu.addItem(.separator())
        menu.add("Pin to Sidebar", #selector(Window.togglePin))
        return menu
    }
}

private extension NSMenu {
    @discardableResult
    func add(
        _ title: LocalizedStringResource, _ action: Selector?, _ key: String = "",
        _ modifiers: NSEvent.ModifierFlags = .command
    ) -> NSMenuItem {
        let item = addItem(withTitle: String(localized: title), action: action, keyEquivalent: key)
        item.keyEquivalentModifierMask = modifiers
        return item
    }
}
