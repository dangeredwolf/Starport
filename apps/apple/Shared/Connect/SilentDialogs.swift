import StarportCore

/// For when there is nobody to ask. Whatever needs an answer does not work then.
final class SilentDialogs: Dialogs {
    func confirmPresence(for purpose: PresencePurpose) async -> Presence { .declined }

    func secret(
        _ request: SecretRequest, about subject: Subject, on connection: Connection?
    ) async -> (secret: String, remember: Bool)? { nil }

    func trust(
        _ question: TrustQuestion, about subject: Subject, on connection: Connection?
    ) async -> (isTrusted: Bool, remember: Bool) { (false, false) }

    func conflict(
        over item: Transfer.Item, of transfer: Transfer
    ) async -> ConflictAnswer { ConflictAnswer(resolution: .stop, forAll: false) }
}
