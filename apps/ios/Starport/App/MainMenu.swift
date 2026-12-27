import UIKit

/// The commands in the menu bar of an iPad, and what holding ⌘ shows.
///
/// Whoever is responsible for what is on the screen responds to them.
enum MainMenu {
    static func build(with builder: any UIMenuBuilder) {
        builder.remove(menu: .format)
        builder.insertChild(
            menu([
                command("Connect to Server…", #selector(Commands.connectToServer), "k"),
                command("New Folder…", #selector(Commands.newFolder), "n", [.command, .shift]),
                UICommand(title: String(localized: "New Symbolic Link…"), action: #selector(Commands.newSymlink)),
                UICommand(title: String(localized: "New Vault…"), action: #selector(Commands.newVault)),
                UICommand(title: String(localized: "Lock Vault"), action: #selector(Commands.lockVault)),
                command("Upload Files…", #selector(Commands.uploadFiles), "u"),
            ]), atStartOfMenu: .file)
        builder.insertChild(
            menu([
                command("Get Info", #selector(Commands.showInfo), "i"),
                UICommand(title: String(localized: "Show Original"), action: #selector(Commands.showOriginalSelection)),
                command("Download", #selector(Commands.downloadSelection), "d"),
                UICommand(title: String(localized: "Rename…"), action: #selector(Commands.renameSelection)),
                UICommand(title: String(localized: "Permissions…"), action: #selector(Commands.editPermissions)),
                command("Move…", #selector(Commands.moveSelection), "m", [.command, .shift]),
                UICommand(
                    title: String(localized: "Copy to Server…"), action: #selector(Commands.copySelectionToServer)),
                command("Delete…", #selector(Commands.deleteSelection), "\u{8}"),
            ]), atEndOfMenu: .file)
        builder.insertChild(
            menu([
                command("as List", #selector(Commands.showAsList), "1"),
                command("as Icons", #selector(Commands.showAsIcons), "2"),
                command("Show Hidden Files", #selector(Commands.toggleHiddenFiles), ".", [.command, .shift]),
                command("Refresh", #selector(Commands.refreshFolder), "r"),
            ]), atStartOfMenu: .view)
        let go = UIMenu(
            title: String(localized: "Go"),
            children: [
                command("Back", #selector(Commands.goBack), "["),
                command("Enclosing Folder", #selector(Commands.goUp), UIKeyCommand.inputUpArrow),
                command("Transfers", #selector(Commands.showTransfers), "t", [.command, .shift]),
            ])
        builder.insertSibling(go, afterMenu: .view)
    }

    private static func menu(_ children: [UIMenuElement]) -> UIMenu {
        UIMenu(options: .displayInline, children: children)
    }

    private static func command(
        _ title: LocalizedStringResource, _ action: Selector, _ key: String, _ modifiers: UIKeyModifierFlags = .command
    ) -> UIKeyCommand {
        UIKeyCommand(title: String(localized: title), action: action, input: key, modifierFlags: modifiers)
    }
}

@objc protocol Commands {
    @objc optional func connectToServer()
    @objc optional func newFolder()
    @objc optional func newSymlink()
    @objc optional func newVault()
    @objc optional func lockVault()
    @objc optional func uploadFiles()
    @objc optional func showInfo()
    @objc optional func showOriginalSelection()
    @objc optional func downloadSelection()
    @objc optional func renameSelection()
    @objc optional func editPermissions()
    @objc optional func moveSelection()
    @objc optional func copySelectionToServer()
    @objc optional func deleteSelection()
    @objc optional func showAsList()
    @objc optional func showAsIcons()
    @objc optional func toggleHiddenFiles()
    @objc optional func refreshFolder()
    @objc optional func goBack()
    @objc optional func goUp()
    @objc optional func showTransfers()
}
