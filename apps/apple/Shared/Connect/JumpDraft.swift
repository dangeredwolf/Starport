import Foundation
import StarportCore

/// What a form says about which SSH servers to go through: a choice, and what was typed if it takes that.
struct JumpDraft: Equatable {
    private let choices: JumpChoices
    let titles: [String]
    var selected: Int
    var typed: String

    init(_ choices: JumpChoices) {
        self.choices = choices
        titles = choices.titles()
        selected = Int(choices.selected())
        typed = choices.typed()
    }

    /// Whether it is a server that is not in the list, which has to be typed.
    var isOther: Bool { selected == titles.count - 1 }

    /// Fails if something was typed that makes no sense, or nothing at all.
    func read() throws -> [Jump] { try choices.through(selected: UInt32(max(selected, 0)), typed: typed) }

    static let typedHint = "user@host:port"
    static var typedNote: String {
        String(localized: "Separate several servers with commas. SSH aliases work as well.")
    }

    static func == (one: JumpDraft, other: JumpDraft) -> Bool {
        (one.titles, one.selected, one.typed) == (other.titles, other.selected, other.typed)
    }
}
