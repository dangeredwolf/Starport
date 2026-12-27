import Foundation
import StarportCore

/// How to ask for what a server calls either a password or a secret key.
struct SecretWords {
    private let isKey: Bool
    private let server: String

    init(_ server: SavedServer) {
        isKey = server.kind.isS3
        self.server = server.title
    }

    var label: String {
        isKey ? String(localized: "Secret Key") : String(localized: "Password")
    }

    func title(user: String) -> String {
        isKey
            ? String(localized: "Secret key for \(user) on “\(server)”")
            : String(localized: "Password for \(user) on “\(server)”")
    }

    var refusal: String {
        isKey
            ? String(localized: "That secret key was not accepted")
            : String(localized: "That password was not accepted")
    }

    func advice(user: String, host: String) -> String {
        isKey
            ? String(localized: "Check the secret key for \(user) on \(host) and try again.")
            : String(localized: "Check the password for \(user) on \(host) and try again.")
    }

    /// What was tried before asking, one per line.
    static func tried(_ attempts: [String]) -> String {
        let list = attempts.map { "• \($0)" }.joined(separator: "\n")
        return String(localized: "Starport tried these first:\n\(list)", comment: "Followed by a list")
    }

    /// The name of a server, with its host if that is something else.
    static func name(of server: SavedServer, host: String) -> String {
        host == server.title
            ? Words.quoted(host)
            : String(localized: "“\(server.title)” (\(host))", comment: "The name of a server, and its host")
    }

    func impersonation(problem: String) -> String {
        isKey
            ? String(
                localized: "Someone could be impersonating the server to get your files. The problem is: \(problem)")
            : String(
                localized: "Someone could be impersonating the server to get your password. The problem is: \(problem)")
    }
}
