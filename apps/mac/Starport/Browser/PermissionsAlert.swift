import AppKit
import StarportCore

/// Asks for permissions. They are there twice: as boxes to check, and as a number.
final class PermissionsAlert: NSObject, NSTextFieldDelegate {
    let alert = NSAlert()
    let octal = NSTextField()
    private(set) var edit: ModeEdit
    private var boxes: [NSButton] = []

    init(title: String, edit: ModeEdit) {
        self.edit = edit
        super.init()
        alert.messageText = title
        alert.addButton(withTitle: String(localized: "Apply"))
        alert.addButton(withTitle: String(localized: "Cancel"))

        var rows: [[NSView]] = [
            [NSGridCell.emptyContentView] + Permissions.rights.map { Self.label($0) as NSView }
        ]
        for (row, name) in Permissions.classes.enumerated() {
            rows.append(
                [Self.label(name)]
                    + Permissions.rights.enumerated().map { column, right -> NSView in
                        let check = self.box("", Permissions.bit(class: row, right: column))
                        check.setAccessibilityLabel("\(name): \(right)")
                        return check
                    })
        }
        let grid = NSGridView(views: rows)
        grid.rowSpacing = 6
        grid.columnSpacing = 16
        for column in 1...Permissions.rights.count { grid.column(at: column).xPlacement = .center }

        let special = NSStackView(
            views: Permissions.special.enumerated().map { self.box($1, Permissions.bit(special: $0)) })
        special.spacing = 12

        octal.placeholderString = String(localized: "Mixed")
        octal.setAccessibilityLabel(String(localized: "Octal"))
        octal.delegate = self
        octal.widthAnchor.constraint(equalToConstant: 70).isActive = true
        let number = NSStackView(views: [Self.label(String(localized: "Octal")), octal])

        let stack = NSStackView(views: [grid, special, number])
        stack.orientation = .vertical
        stack.spacing = 14
        stack.frame.size = stack.fittingSize
        alert.accessoryView = stack
        alert.window.initialFirstResponder = octal
        showBoxes()
        octal.stringValue = edit.octal
    }

    private static func label(_ text: String) -> NSTextField {
        let label = NSTextField(labelWithString: text)
        label.textColor = .secondaryLabelColor
        return label
    }

    private func box(_ title: String, _ permission: UInt32) -> NSButton {
        let box = NSButton(checkboxWithTitle: title, target: self, action: #selector(toggle))
        box.tag = Int(permission)
        boxes.append(box)
        return box
    }

    @objc private func toggle(_ box: NSButton) {
        edit = edit.toggling(UInt32(box.tag))
        showBoxes()
        octal.stringValue = edit.octal
        alert.buttons.first?.isEnabled = true
    }

    func controlTextDidChange(_ notification: Notification) {
        let typed = edit.typing(octal.stringValue)
        alert.buttons.first?.isEnabled = typed != nil
        guard let typed else { return }
        edit = typed
        showBoxes()
    }

    private func showBoxes() {
        for box in boxes {
            let isOn = edit.isOn(UInt32(box.tag))
            // Only for as long as it is, so that nobody gets back there by clicking.
            box.allowsMixedState = isOn == nil
            box.state = isOn.map { $0 ? .on : .off } ?? .mixed
        }
    }
}
