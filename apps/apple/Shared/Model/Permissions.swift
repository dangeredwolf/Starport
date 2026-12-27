import StarportCore

/// What there is to allow on servers that know the permissions of Unix, in the usual order.
nonisolated enum Permissions {
    static let classes = [
        String(localized: "Owner"), String(localized: "Group", comment: "The users that a file belongs to"),
        String(localized: "Others", comment: "All other users"),
    ]
    static let rights = [String(localized: "Read"), String(localized: "Write"), String(localized: "Execute")]
    static let special = [
        String(localized: "Set User ID"), String(localized: "Set Group ID"),
        String(localized: "Sticky", comment: "The “sticky bit”, a permission of Unix"),
    ]

    static func bit(class row: Int, right column: Int) -> UInt32 { 0o400 >> UInt32(3 * row + column) }
    static func bit(special index: Int) -> UInt32 { 0o4000 >> UInt32(index) }
}

nonisolated extension ModeEdit {
    /// `nil` if some files have it and others do not. Unless that is changed, it stays that way.
    func isOn(_ permission: UInt32) -> Bool? { mixed & permission != 0 ? nil : on & permission != 0 }

    /// After a click on its box. What was mixed is on for all files then.
    func toggling(_ permission: UInt32) -> ModeEdit {
        changeMode(edit: self, permission: permission, isOn: isOn(permission) != true)
    }

    /// Like `755`. Empty as long as that is not the same for all files.
    var octal: String { modeText(edit: self) ?? "" }

    /// What it becomes when the user types a number, or `nil` if that is not one, or not yet.
    func typing(_ text: String) -> ModeEdit? { text == octal ? self : parseMode(text: text) }
}
