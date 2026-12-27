import Foundation
import StarportCore

// What the user gets to read when something is asked. How it looks is up to each app.

struct SecretText {
    let title: String
    let message: String
    /// What to enter.
    let prompt: String
    /// Whether nobody should see what is entered.
    var isSecret = true
    /// What the button says.
    var action = String(localized: "Connect")
    /// Good for this one time only, so there is no point in remembering it.
    var isCode = false

    init(_ request: SecretRequest, about subject: Subject) {
        let server = subject.server
        switch request {
        case .password(let user, let host, _, let attempts, let retry):
            let words = SecretWords(server)
            prompt = words.label
            title = retry ? words.refusal : words.title(user: user)
            var parts: [String] = []
            if retry { parts.append(words.advice(user: user, host: host)) }
            if !attempts.isEmpty { parts.append(SecretWords.tried(attempts)) }
            if server.kind.revealsPassword {
                parts.append(
                    String(localized: "This connection is not encrypted. Others on the network can read the password."))
            }
            message = subject.explained(parts.joined(separator: "\n\n"))
        case .keyPassphrase(let name, _, let retry):
            #if os(macOS)
            let key = (name as NSString).abbreviatingWithTildeInPath
            #else
            let key = Words.quoted(name)
            #endif
            prompt = String(localized: "Passphrase")
            title = retry
                ? String(localized: "That passphrase was not correct")
                : String(localized: "Passphrase for your SSH key")
            message = subject.explained(
                String(localized: "“\(server.title)” accepts the key \(key), which is locked with a passphrase."))
        case .vault(let folder, _, let retry):
            let path = RemotePath(folder)
            prompt = String(localized: "Password")
            title = retry
                ? String(localized: "That password was not correct")
                : String(localized: "Password for the vault “\(path.displayName)”")
            message = String(localized: """
                The files in \(folder) on “\(server.title)” are encrypted with Cryptomator. They are \
                decrypted on this device, and the server does not get to see the password.
                """)
            action = String(localized: "Unlock")
        case .challenge(let host, let instructions, let prompt, let echo):
            self.prompt = prompt.trimmingCharacters(in: CharacterSet(charactersIn: ": \n"))
            title = String(localized: "“\(server.title)” asks: \(self.prompt)")
            message = subject.explained(
                instructions.isEmpty ? String(localized: "To log in to \(host).") : instructions)
            isSecret = !echo
            isCode = true
        }
    }
}

struct TrustText {
    let title: String
    let message: String
    let fingerprint: (title: String, value: String)
    /// Whether something may be wrong, and not just new.
    let isWarning: Bool
    /// What the button says.
    var action = String(localized: "Trust and Connect")

    init(_ question: TrustQuestion, about subject: Subject) {
        let server = subject.server
        switch question {
        case .unknownHost(let host, let algorithm, let value, let knownAlgorithms):
            let name = SecretWords.name(of: server, host: host)
            fingerprint = (algorithm, value)
            isWarning = !knownAlgorithms.isEmpty
            if isWarning {
                title = String(localized: "\(name) has a new type of key")
                let known = knownAlgorithms.formatted(.list(type: .and, width: .narrow))
                message = subject.explained(String(localized: """
                    Its key was previously of type \(known). A \
                    new type is normal after a server upgrade, but could also mean that someone is \
                    impersonating the server.
                    """))
            } else {
                title = subject.target == nil
                    ? String(localized: "Trust the server \(name)?") : String(localized: "Trust the jump host \(name)?")
                #if os(macOS)
                message = subject.explained(String(localized: """
                    You haven't connected to this server before. You can verify its fingerprint below.
                    """))
                #else
                message = subject.explained(String(localized: """
                    You haven't connected to this server from here before. You can verify its fingerprint below.
                    """))
                #endif
            }
        case .certificate(let host, let value, let problem):
            title = String(localized: "The certificate of “\(host)” cannot be verified")
            message = SecretWords(server).impersonation(problem: problem)
            fingerprint = (String(localized: "Fingerprint"), value)
            isWarning = true
        case .command(_, let commandLine):
            title = String(localized: "Run this command to connect to “\(server.title)”?")
            message = subject.explained(String(localized: """
                Your SSH configuration uses it to reach the server. Only go on if you know what it does.
                """))
            fingerprint = (String(localized: "Command"), commandLine)
            isWarning = true
            action = String(localized: "Run and Connect")
        }
    }
}

struct ConflictText {
    let title: String
    let message: String
    /// In order. The last one is the way out.
    let choices: [(title: String, resolution: Resolution)]
    /// Whether the same may come up again.
    let hasMore: Bool

    init(over item: Transfer.Item, of transfer: Transfer) {
        hasMore = transfer.count > 1
        title = String(localized: "“\(item.name)” already exists in “\(transfer.place)”")
        message = item.isFolder
            ? String(localized: "Merging replaces only files with matching names.")
            : String(localized: "“Keep Both” renames the incoming file.")
        choices = [
            (item.isFolder ? String(localized: "Merge") : String(localized: "Replace"), .replace),
            (String(localized: "Keep Both"), .keepBoth),
            // With nothing else to go on with, that is to cancel.
            hasMore ? (String(localized: "Skip"), .skip) : (String(localized: "Cancel"), .stop),
        ]
    }
}
