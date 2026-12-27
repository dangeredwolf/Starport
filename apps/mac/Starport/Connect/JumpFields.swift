import AppKit

/// Asks which SSH servers to go through: a menu, and somewhere to type if it takes that.
final class JumpFields: NSObject, NSTextFieldDelegate {
    var draft: JumpDraft { didSet { show() } }
    var onChange: () -> Void = {}
    let menu = NSPopUpButton()
    let other = NSTextField()

    init(_ draft: JumpDraft) {
        self.draft = draft
        super.init()
        menu.target = self
        menu.action = #selector(chosen)
        other.placeholderString = JumpDraft.typedHint
        other.toolTip = JumpDraft.typedNote
        other.delegate = self
        show()
    }

    private func show() {
        if menu.itemTitles != draft.titles {
            menu.removeAllItems()
            // Not by title, as two servers may have the same.
            for title in draft.titles { menu.menu?.addItem(NSMenuItem(title: title, action: nil, keyEquivalent: "")) }
        }
        menu.selectItem(at: draft.selected)
        if other.stringValue != draft.typed { other.stringValue = draft.typed }
    }

    @objc private func chosen() {
        draft.selected = menu.indexOfSelectedItem
        onChange()
        if draft.isOther { other.window?.makeFirstResponder(other) }
    }

    func controlTextDidChange(_ notification: Notification) {
        draft.typed = other.stringValue
        onChange()
    }
}
