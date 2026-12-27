import AppKit

extension ServerIcon {
    /// The usual one, and then all of them. What each stands for is its `representedObject`.
    static func menuItems(selected: ServerIcon?) -> [NSMenuItem] {
        let automatic = NSMenuItem(title: String(localized: "Automatic"), action: nil, keyEquivalent: "")
        automatic.state = selected == nil ? .on : .off
        return [automatic, .separator()] + allCases.map { icon in
            let item = NSMenuItem(title: icon.title, action: nil, keyEquivalent: "")
            item.image = NSImage(systemSymbolName: icon.symbol, accessibilityDescription: nil)
            item.representedObject = icon
            item.state = icon == selected ? .on : .off
            return item
        }
    }
}
