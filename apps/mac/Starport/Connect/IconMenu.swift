import AppKit

extension ServerIcon {
    /// The usual one, and then all of them. What each stands for is its `representedObject`.
    static func menuItems(selected: ServerIcon?) -> [NSMenuItem] {
        choices(allCases, selected: selected, title: \.title) {
            NSImage(systemSymbolName: $0.symbol, accessibilityDescription: nil)
        }
    }
}

extension ServerColor {
    /// The same for colors.
    static func menuItems(selected: ServerColor?) -> [NSMenuItem] {
        choices(allCases, selected: selected, title: \.title) {
            NSImage(systemSymbolName: "circle.fill", accessibilityDescription: nil)?
                .withSymbolConfiguration(.init(paletteColors: [$0.color]))
        }
    }
}

private func choices<Choice: Equatable>(
    _ all: [Choice], selected: Choice?, title: (Choice) -> String, image: (Choice) -> NSImage?
) -> [NSMenuItem] {
    let automatic = NSMenuItem(title: String(localized: "Automatic"), action: nil, keyEquivalent: "")
    automatic.state = selected == nil ? .on : .off
    return [automatic, .separator()] + all.map { choice in
        let item = NSMenuItem(title: title(choice), action: nil, keyEquivalent: "")
        item.image = image(choice)
        item.representedObject = choice
        item.state = choice == selected ? .on : .off
        return item
    }
}
