import Foundation
import StarportCore

/// Goes with `failureTitle`.
func failureSymbol(_ error: any Error) -> String {
    if error.isCancellation { return "xmark.circle" }
    let isUntrusted = (error as? StarportError)?.kind == .untrusted
    return isUntrusted ? "exclamationmark.shield" : "exclamationmark.triangle"
}

/// What went wrong with a folder or its server, in place of the files.
func failureTitle(_ error: any Error, server: SavedServer?) -> String {
    if error.isCancellation { return String(localized: "Stopped") }
    let name = server?.title
    return switch (error as? StarportError)?.kind {
    case .unreachable:
        name.map { String(localized: "Couldn't Connect to “\($0)”") }
            ?? String(localized: "Couldn't Connect to the Server")
    case .authenticationFailed:
        name.map { String(localized: "Couldn't Log In to “\($0)”") }
            ?? String(localized: "Couldn't Log In to the Server")
    case .untrusted:
        name.map { String(localized: "The Identity of “\($0)” Was Not Accepted") }
            ?? String(localized: "The Identity of the Server Was Not Accepted")
    case .connectionLost, .timedOut:
        name.map { String(localized: "Lost Contact with “\($0)”") }
            ?? String(localized: "Lost Contact with the Server")
    case .notFound: String(localized: "This Folder Does Not Exist")
    case .permissionDenied: String(localized: "You May Not Open This Folder")
    default: String(localized: "Something Went Wrong")
    }
}
