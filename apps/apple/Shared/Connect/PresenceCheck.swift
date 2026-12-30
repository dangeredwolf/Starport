import LocalAuthentication
import StarportCore

/// What the user confirms that it is them for.
enum PresencePurpose {
    case connecting(SavedServer)
    /// From now on, connecting takes that as well.
    case guarding(SavedServer)
    /// Whoever connects from now on may not have to any more.
    case changing(SavedServer)

    /// On the Mac, the system puts this at the end of a sentence that begins with the name of the app.
    var reason: String {
        #if os(macOS)
        switch self {
        case .connecting(let server): String(localized: "connect to “\(server.title)”")
        case .guarding(let server): String(localized: "protect “\(server.title)”")
        case .changing(let server): String(localized: "change how “\(server.title)” is protected")
        }
        #else
        switch self {
        case .connecting(let server): String(localized: "Connect to “\(server.title)”")
        case .guarding(let server): String(localized: "Protect “\(server.title)”")
        case .changing(let server): String(localized: "Change how “\(server.title)” is protected")
        }
        #endif
    }
}

/// Touch ID, Face ID or whatever else unlocks this device, which is always the password or passcode as well.
final class PresenceCheck {
    private let context = LAContext()

    /// What people know it as here. The first word of a sentence, or the only one.
    static var method: String {
        let context = LAContext()
        // It says nothing before it was asked this.
        _ = context.canEvaluatePolicy(.deviceOwnerAuthentication, error: nil)
        return switch context.biometryType {
        case .faceID: String(localized: "Face ID")
        case .touchID: String(localized: "Touch ID")
        case .opticID: String(localized: "Optic ID")
        default:
            #if os(macOS)
            String(localized: "Password")
            #else
            String(localized: "Passcode")
            #endif
        }
    }

    /// If the task is cancelled, the question goes away.
    static func run(for purpose: PresencePurpose) async -> Presence {
        let check = PresenceCheck()
        return await withTaskCancellationHandler {
            await check.run(purpose.reason)
        } onCancel: {
            Task { @MainActor in check.context.invalidate() }
        }
    }

    private func run(_ reason: String) async -> Presence {
        guard !Task.isCancelled else { return .declined }
        return await withCheckedContinuation { continuation in
            // Comes back on a queue of its own.
            context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { @Sendable isOwner, error in
                continuation.resume(returning: Self.presence(isOwner, error))
            }
        }
    }

    nonisolated static func presence(_ isOwner: Bool, _ error: (any Error)?) -> Presence {
        if isOwner { return .confirmed }
        // With a passcode, there always is a way. Anything else is up to who is there.
        return (error as? LAError)?.code == .passcodeNotSet ? .unavailable : .declined
    }
}

/// There would be no way to connect to a server that needs a confirmation.
struct PresenceUnavailable: LocalizedError {
    var errorDescription: String? {
        #if os(macOS)
        String(localized: "This Mac cannot confirm that it is you. Set a password for your account first.")
        #else
        String(localized: "This device cannot confirm that it is you. Set a passcode in Settings first.")
        #endif
    }
}

extension ServerList {
    /// Whether `mayChange` has a question.
    func asksBeforeChanging(_ id: SavedServer.ID, to replacement: SavedServer?) -> Bool {
        guard let current = self[id] else { return false }
        return current.losesGuard(to: replacement) || (!current.isGuarded && replacement?.isGuarded == true)
    }

    /// To be asked before a server that is in the list is saved with other details, or removed if there are none. If
    /// this has to do with whether the user must confirm that it is them, they have to do so now. Returns whether to
    /// go on.
    func mayChange(_ id: SavedServer.ID, to replacement: SavedServer?, asking dialogs: any Dialogs) async throws -> Bool {
        guard asksBeforeChanging(id, to: replacement), let current = self[id] else { return true }
        let isLost = current.losesGuard(to: replacement)
        switch await dialogs.confirmPresence(for: isLost ? .changing(current) : .guarding(current)) {
        case .confirmed: return true
        case .declined: return false
        case .unavailable:
            // Nobody could connect like that. Without this, there would be no way out of it.
            guard isLost else { throw PresenceUnavailable() }
            return true
        }
    }
}
