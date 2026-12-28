#if os(macOS)
import AppKit
#else
import UIKit
#endif

/// What color the icon of a server can have in lists, if the user prefers something else than the usual one.
nonisolated enum ServerColor: String, CaseIterable, Identifiable, Sendable {
    // These names are saved, and the same in all apps.
    case red, orange, yellow, green, teal, blue, purple, pink, gray

    var id: Self { self }

    var title: String {
        switch self {
        case .red: String(localized: "Red")
        case .orange: String(localized: "Orange")
        case .yellow: String(localized: "Yellow")
        case .green: String(localized: "Green")
        case .teal: String(localized: "Teal")
        case .blue: String(localized: "Blue")
        case .purple: String(localized: "Purple")
        case .pink: String(localized: "Pink")
        case .gray: String(localized: "Gray")
        }
    }

    // Those of the system look right in light and dark mode.
    #if os(macOS)
    var color: NSColor {
        switch self {
        case .red: .systemRed
        case .orange: .systemOrange
        case .yellow: .systemYellow
        case .green: .systemGreen
        case .teal: .systemTeal
        case .blue: .systemBlue
        case .purple: .systemPurple
        case .pink: .systemPink
        case .gray: .systemGray
        }
    }
    #else
    var color: UIColor {
        switch self {
        case .red: .systemRed
        case .orange: .systemOrange
        case .yellow: .systemYellow
        case .green: .systemGreen
        case .teal: .systemTeal
        case .blue: .systemBlue
        case .purple: .systemPurple
        case .pink: .systemPink
        case .gray: .systemGray
        }
    }

    /// For menus, which would show anything else in a color of their own.
    func image(_ symbol: String = "circle.fill") -> UIImage? {
        UIImage(systemName: symbol)?.withTintColor(color, renderingMode: .alwaysOriginal)
    }
    #endif
}
