import AppKit
import StarportCore

/// Shows what there is to know about files and folders, and asks for permissions if they have any. Those are
/// there twice: as boxes to check, and as a number.
final class InfoAlert: NSObject, NSTextFieldDelegate {
    private static let width: CGFloat = 340

    let alert = NSAlert()
    let octal = NSTextField()
    /// `nil` if there are none that could be changed.
    private(set) var edit: ModeEdit?
    private let items: [FileItem]
    private let stack = NSStackView()
    private let details = NSGridView()
    private let size = InfoAlert.value("")
    private let contents = InfoAlert.value("")
    private let warning = InfoAlert.value("")
    private let progress = NSProgressIndicator()
    private var boxes: [NSButton] = []

    /// `problem` is why there are no permissions, if there should be some.
    init(_ files: [(path: RemotePath, item: FileItem)], edit: ModeEdit?, problem: String?, totals: MeasuredTotals) {
        self.edit = edit
        items = files.map(\.item)
        super.init()
        alert.messageText = String(localized: "\(Words.nameOrCount(items.map(\.name))) Info")

        let single = items.count == 1 ? items.first : nil
        if let single { add(String(localized: "Kind"), Self.value(FileKinds.description(of: single))) }
        let folders = Set(files.map { $0.path.parent() })
        if folders.count == 1, let folder = folders.first {
            let path = Self.value(folder.text)
            path.isSelectable = true
            add(String(localized: "Where", comment: "The folder that something is in"), path)
        }
        progress.style = .spinning
        progress.controlSize = .small
        progress.isDisplayedWhenStopped = false
        progress.setAccessibilityLabel(String(localized: "Calculating…", comment: "The size of a folder"))
        let sizes = NSStackView(views: [size, progress])
        sizes.spacing = 6
        add(String(localized: "Size"), sizes)
        add(String(localized: "Contains", comment: "Followed by how many files and folders"), contents)
        if let modified = single?.modifiedText {
            add(String(localized: "Modified", comment: "When a file was changed"), Self.value(modified))
        }
        details.rowSpacing = 6
        details.columnSpacing = 10
        details.rowAlignment = .firstBaseline
        details.column(at: 0).xPlacement = .trailing
        warning.textColor = .secondaryLabelColor

        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 14
        stack.widthAnchor.constraint(equalToConstant: Self.width).isActive = true
        stack.addArrangedSubview(details)
        stack.addArrangedSubview(warning)
        if let edit {
            alert.addButton(withTitle: String(localized: "Apply"))
            alert.addButton(withTitle: String(localized: "Cancel"))
            addPermissions(edit)
            alert.window.initialFirstResponder = octal
        } else {
            alert.addButton(withTitle: String(localized: "Close"))
            if let problem {
                stack.addArrangedSubview(Self.heading())
                stack.addArrangedSubview(Self.value(Words.sentence(problem)))
            }
        }
        alert.accessoryView = stack
        show(totals)
    }

    /// To be called with everything newer while this is open.
    func show(_ totals: MeasuredTotals) {
        let exact = totals.exactSizeText(of: items).map { " (\($0))" } ?? ""
        show(totals.sizeText(of: items).map { $0 + exact }, in: size, row: size.superview)
        show(totals.contentsText(of: items), in: contents, row: contents)
        if totals.isRunning { progress.startAnimation(nil) } else { progress.stopAnimation(nil) }
        let text = totals.warning(of: items)
        warning.stringValue = text ?? ""
        warning.isHidden = text == nil
        // The alert does not notice by itself.
        let fitting = stack.fittingSize
        guard fitting != stack.frame.size else { return }
        stack.frame.size = fitting
        alert.layout()
    }

    private func show(_ text: String?, in label: NSTextField, row: NSView?) {
        label.stringValue = text ?? ""
        guard let row, let cell = details.cell(for: row) else { return }
        cell.row?.isHidden = text == nil
    }

    private func add(_ name: String, _ value: NSView) {
        let label = Self.label(name)
        details.addRow(with: [label, value])
        // Keep the value column in place as the size and counts change.
        let names = details.column(at: 0)
        names.width = max(names.width, label.fittingSize.width)
    }

    private func addPermissions(_ edit: ModeEdit) {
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

        for view in [Self.heading(), grid, special, number] { stack.addArrangedSubview(view) }
        showBoxes()
        octal.stringValue = edit.octal
    }

    private static func label(_ text: String) -> NSTextField {
        let label = NSTextField(labelWithString: text)
        label.textColor = .secondaryLabelColor
        return label
    }

    private static func value(_ text: String) -> NSTextField {
        let label = NSTextField(wrappingLabelWithString: text)
        label.isSelectable = false
        // Beside the names. Without a width it would not know where to wrap.
        label.preferredMaxLayoutWidth = width - 90
        return label
    }

    private static func heading() -> NSTextField {
        let label = NSTextField(labelWithString: String(localized: "Permissions"))
        label.font = .boldSystemFont(ofSize: NSFont.systemFontSize)
        return label
    }

    private func box(_ title: String, _ permission: UInt32) -> NSButton {
        let box = NSButton(checkboxWithTitle: title, target: self, action: #selector(toggle))
        box.tag = Int(permission)
        boxes.append(box)
        return box
    }

    @objc private func toggle(_ box: NSButton) {
        guard let toggled = edit?.toggling(UInt32(box.tag)) else { return }
        edit = toggled
        showBoxes()
        octal.stringValue = toggled.octal
        alert.buttons.first?.isEnabled = true
    }

    func controlTextDidChange(_ notification: Notification) {
        let typed = edit?.typing(octal.stringValue)
        alert.buttons.first?.isEnabled = typed != nil
        guard let typed else { return }
        edit = typed
        showBoxes()
    }

    private func showBoxes() {
        guard let edit else { return }
        for box in boxes {
            let isOn = edit.isOn(UInt32(box.tag))
            // Only for as long as it is, so that nobody gets back there by clicking.
            box.allowsMixedState = isOn == nil
            box.state = isOn.map { $0 ? .on : .off } ?? .mixed
        }
    }
}
