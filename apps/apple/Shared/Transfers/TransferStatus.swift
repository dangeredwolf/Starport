import Foundation
import StarportCore

struct TransferStatus {
    let title: String
    let detail: String

    init(_ transfer: Transfer) {
        let skipped = transfer.isOver ? transfer.skipped : 0
        let isPartial = skipped > 0 && skipped < transfer.count
        // There can be thousands, and mostly it is enough to know how many.
        let count = isPartial ? transfer.count - skipped : transfer.count
        let what = count == 1
            ? Words.nameOrCount(transfer.items.filter { !isPartial || !$0.wasSkipped }.map(\.name)) : Words.items(count)
        let problems = transfer.problems
        guard transfer.isOver else {
            title = transfer.doing(what)
            detail = transfer.waiting ?? transfer.progress.text
            return
        }
        let left = isPartial
            ? String(localized: "\(skipped) skipped", comment: "How many files were not replaced") : ""
        let amount = Words.row(transfer.progress.totals.amount, left)
        if !problems.isEmpty {
            title = transfer.hasFailed ? transfer.notDone(what) : transfer.doneWithProblems(what)
            let summary = problems.count == 1
                ? problems[0]
                : String(localized: "\(problems.count) problems. \(problems[0])", comment: "The first one follows")
            detail = Words.row(summary, left)
        } else if transfer.wasPaused {
            title = String(localized: "Paused: \(what)")
            detail = amount
        } else if transfer.wasCancelled {
            title = String(localized: "Stopped: \(what)")
            detail = amount
        } else if skipped > 0, !isPartial {
            title = String(localized: "Skipped \(what)")
            detail = String(localized: "Nothing was replaced.")
        } else {
            title = transfer.done(what)
            detail = amount
        }
    }
}

extension Transfer {
    /// Why it does not go on right now. Nothing if it does.
    fileprivate var waiting: String? {
        let name = serverTitle
        switch phase {
        case .queued:
            return withAmount(String(localized: "Waiting for other transfers"))
        case .pausing:
            return String(localized: "Pausing…")
        case .paused:
            return withAmount(String(localized: "Paused"))
        case .waitingForConnection:
            guard let trouble else { return withAmount(String(localized: "Waiting for “\(name)”")) }
            return triesAgain
                ? String(localized: "\(trouble). Trying again soon", comment: "After the reason why it did not work")
                : trouble
        case .waitingForUser:
            switch need {
            case .signIn:
                return String(localized: "Resume to sign in to “\(name)”")
            case .conflict:
                return String(localized: "Something with this name already exists")
            case .consent:
                return direction == .move
                    ? String(localized: "Interrupted. Resume to go on moving, which deletes the originals")
                    : String(localized: "Interrupted. Resume to go on replacing files, which may have changed since")
            case .server:
                return isServerKnown
                    ? String(localized: "“\(name)” has another address now. Resume if it is still the same server")
                    : String(localized: "“\(name)” is not saved any more")
            case nil:
                return nil
            }
        case .preparing, .transferring, .failed, .completed, .cancelled:
            return nil
        }
    }

    private func withAmount(_ text: String) -> String {
        guard progress.totals.bytesDone > 0 || progress.totals.filesDone > 0 else { return text }
        let amount = TransferProgress(
            totals: progress.totals, speed: nil, secondsLeft: nil, permille: progress.permille)
        return Words.row(text, amount.text)
    }

    /// Where things come from and where they are going to.
    var route: String {
        switch direction {
        case .download: String(localized: "From “\(serverTitle)” to “\(place)”")
        case .delete: String(localized: "On “\(serverTitle)”")
        case .upload, .copy, .move:
            if let sourceTitle {
                String(localized: "From “\(sourceTitle)” to “\(place)” on “\(serverTitle)”")
            } else {
                String(localized: "To “\(place)” on “\(serverTitle)”")
            }
        }
    }
}

/// What it does, in whole sentences. `what` is a name in quotation marks or a number of items.
extension Transfer {
    fileprivate func doing(_ what: String) -> String {
        switch direction {
        case .download: String(localized: "Downloading \(what)")
        case .upload: String(localized: "Uploading \(what) to “\(place)”")
        case .copy: String(localized: "Copying \(what) to “\(place)”")
        case .move: String(localized: "Moving \(what) to “\(place)”")
        case .delete: String(localized: "Deleting \(what)")
        }
    }

    fileprivate func done(_ what: String) -> String {
        switch direction {
        case .download: String(localized: "Downloaded \(what)")
        case .upload: String(localized: "Uploaded \(what) to “\(place)”")
        case .copy: String(localized: "Copied \(what) to “\(place)”")
        case .move: String(localized: "Moved \(what) to “\(place)”")
        case .delete: String(localized: "Deleted \(what)")
        }
    }

    fileprivate func doneWithProblems(_ what: String) -> String {
        switch direction {
        case .download: String(localized: "Downloaded \(what), with problems")
        case .upload: String(localized: "Uploaded \(what), with problems")
        case .copy: String(localized: "Copied \(what), with problems")
        case .move: String(localized: "Moved \(what), with problems")
        case .delete: String(localized: "Deleted \(what), with problems")
        }
    }

    fileprivate func notDone(_ what: String) -> String {
        switch direction {
        case .download: String(localized: "Couldn't download \(what)")
        case .upload: String(localized: "Couldn't upload \(what) to “\(place)”")
        case .copy: String(localized: "Couldn't copy \(what) to “\(place)”")
        case .move: String(localized: "Couldn't move \(what) to “\(place)”")
        case .delete: String(localized: "Couldn't delete \(what)")
        }
    }

    /// What the user has no permission for, as the beginning of a sentence.
    var deniedTask: String { doing(Words.nameOrCount(denied.map(\.name))) }
}

extension TransferDirection {
    var symbol: String {
        switch self {
        case .download: "arrow.down.circle"
        case .upload: "arrow.up.circle"
        case .copy, .move: "arrow.right.circle"
        case .delete: "trash.circle"
        }
    }
}

extension Totals {
    nonisolated var amount: String {
        let files = Words.files(filesDone)
        return bytes == 0
            ? files
            : String(localized: "\(files), \(Words.bytes(bytesDone))", comment: "“3 files, 2 MB”")
    }
}

extension Transfer.Item {
    var wasSkipped: Bool {
        if case .skipped = state { true } else { false }
    }
}

extension TransferProgress {
    nonisolated var text: String {
        guard totals.files > 0 else { return String(localized: "Preparing…") }
        let done = totals.filesDone.formatted()
        let all = totals.files.formatted()
        var parts: [String] = []
        if !totals.counted {
            if totals.filesDone == 0 {
                return String(localized: "\(Int(clamping: totals.files)) files so far…", comment: "While counting")
            }
            parts.append(String(localized: "\(done) of \(all)+ files", comment: "Not all files are counted yet"))
            if totals.bytesDone > 0 { parts.append(Words.bytes(totals.bytesDone)) }
        } else {
            if totals.files > 1 { parts.append(String(localized: "\(done) of \(all) files")) }
            if totals.bytes > 0 { parts.append(Words.bytes(totals.bytesDone, of: totals.bytes)) }
        }
        if let speed, !totals.counted || totals.bytes > totals.bytesDone {
            parts.append(String(localized: "\(Words.bytes(speed))/s", comment: "Per second"))
        }
        if let secondsLeft {
            let time = Duration.seconds(secondsLeft).formatted(
                .units(allowed: [.hours, .minutes, .seconds], width: .abbreviated, maximumUnitCount: 1))
            parts.append(String(localized: "\(time) left", comment: "Such as “5 min left”"))
        }
        return parts.isEmpty ? String(localized: "Waiting…") : parts.joined(separator: " – ")
    }
}
