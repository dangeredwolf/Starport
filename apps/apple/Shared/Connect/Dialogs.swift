import StarportCore

/// Who a question is about.
struct Subject {
    let server: SavedServer
    /// Where the user wants to get to, if `server` is only on the way there.
    var target: SavedServer?

    /// With a word about that, if it is the case.
    func explained(_ message: String) -> String {
        guard let target else { return message }
        let note = String(localized: "This is the jump host on the way to “\(target.title)”.")
        return message.isEmpty ? note : "\(message)\n\n\(note)"
    }
}

/// How an app puts questions to the user. If the task that asks one is cancelled, the question goes
/// away, and counts as declined.
protocol Dialogs: AnyObject {
    /// Has the system make sure that it is the owner of the device who is using it, and tell them what for.
    func confirmPresence(for purpose: PresencePurpose) async -> Presence

    /// A password, a passphrase or a code. `nil` if the user does not want to give one.
    func secret(
        _ request: SecretRequest, about subject: Subject, on connection: Connection?
    ) async -> (secret: String, remember: Bool)?

    /// Whether to go on although nobody vouches for the server.
    func trust(
        _ question: TrustQuestion, about subject: Subject, on connection: Connection?
    ) async -> (isTrusted: Bool, remember: Bool)

    func conflict(
        over item: Transfer.Item, of transfer: Transfer
    ) async -> ConflictAnswer
}
