import Foundation
import StarportCore

/// Answers the core's questions about one server, from the Keychain where possible and otherwise
/// by asking the user. The core knows when to do what.
@MainActor
final class Questions: Prompter {
    weak var connection: Connection?
    private let server: SavedServer
    private let secrets: any SecretStore
    private let certificates: TrustedCertificates
    private let dialogs: any Dialogs

    init(
        server: SavedServer, secrets: any SecretStore, certificates: TrustedCertificates,
        dialogs: any Dialogs
    ) {
        self.server = server
        self.secrets = secrets
        self.certificates = certificates
        self.dialogs = dialogs
    }

    /// Who a question is about, which may be a server on the way. That goes by the name that the user has given it.
    private func subject(_ jumpHost: String?) -> Subject {
        let server = connection?.server ?? server
        guard let jumpHost else { return Subject(server: server) }
        return Subject(server: SavedServer(host: jumpHost), target: server)
    }

    func confirmPresence() async -> Presence {
        guard !Task.isCancelled else { return .declined }
        return await dialogs.confirmPresence(for: .connecting(connection?.server ?? server))
    }

    nonisolated func savedSecret(purpose: SecretPurpose) async -> String? {
        await secrets.secret(for: purpose)
    }

    nonisolated func saveSecret(purpose: SecretPurpose, secret: String) async {
        await secrets.store(secret, for: purpose)
    }

    func secret(request: SecretRequest, jumpHost: String?) async -> SecretAnswer? {
        guard !Task.isCancelled else { return nil }
        let answer = await dialogs.secret(request, about: subject(jumpHost), on: connection)
        return answer.map { SecretAnswer(secret: $0.secret, remember: $0.remember) }
    }

    func isTrusted(question: TrustQuestion) async -> Bool {
        guard case .certificate(let host, let fingerprint, _) = question else { return false }
        return certificates.contains(fingerprint, for: host)
    }

    func trust(question: TrustQuestion, jumpHost: String?) async -> TrustDecision {
        if case .certificate(let host, let fingerprint, _) = question,
            certificates.contains(fingerprint, for: host)
        {
            return .always
        }
        guard !Task.isCancelled else { return .reject }
        let answer = await dialogs.trust(question, about: subject(jumpHost), on: connection)
        guard answer.isTrusted else { return .reject }
        // The core keeps track of SSH keys. Certificates are up to us.
        guard case .certificate(let host, let fingerprint, _) = question else { return .always }
        if answer.remember { certificates.trust(fingerprint, for: host) }
        return .once
    }

    func connected() async {
        connection?.established()
    }
}
