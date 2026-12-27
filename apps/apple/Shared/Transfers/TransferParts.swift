import Foundation
import StarportCore

/// Something in a transfer, for whoever wants to know all about it.
struct TransferPart {
    let name: String
    let detail: String
    /// From 0 to 1, if it is on its way.
    var progress: Double?
    var isProblem = false
    /// Leaves out only this one, if that is possible.
    var stop: (() -> Void)?
}

/// Some of what is in a transfer, with the most interesting first. These are files if it is a single folder, and
/// otherwise whatever the user has picked.
struct TransferParts {
    var parts: [TransferPart] = []
    /// How many there are that are not mentioned.
    var others = 0

    init() {}

    init(_ transfer: Transfer, most: Int) async {
        let items = transfer.items
        if items.count == 1, items[0].isFolder {
            guard let files = await transfer.files(of: items[0], most: most) else { return }
            fill(files, of: items[0], most: most)
            return
        }
        let ranked = items.map { (item: $0, state: $0.state) }.enumerated().sorted {
            ($0.element.state.rank, $0.offset) < ($1.element.state.rank, $1.offset)
        }
        parts = ranked.prefix(most).map { Self.part($0.element.item, $0.element.state, of: transfer) }
        others = items.count - parts.count
    }

    private static func part(_ item: Transfer.Item, _ state: TransferState, of transfer: Transfer) -> TransferPart {
        let stop = { transfer.cancel(item) }
        switch state {
        case .running:
            guard let totals = item.totals, totals.filesDone > 0 || totals.bytesDone > 0 else {
                return TransferPart(name: item.name, detail: String(localized: "Preparing…"), stop: stop)
            }
            let isKnown = totals.counted && totals.bytes > 0
            return TransferPart(
                name: item.name, detail: Words.bytes(totals.bytesDone, of: totals.bytes),
                progress: isKnown ? Double(totals.bytesDone) / Double(totals.bytes) : nil, stop: stop)
        case .waiting:
            return TransferPart(name: item.name, detail: String(localized: "Waiting…"), stop: stop)
        case .interrupted:
            return TransferPart(name: item.name, detail: String(localized: "Interrupted"), stop: stop)
        case .skipped:
            return TransferPart(name: item.name, detail: String(localized: "Skipped"))
        case .cancelled:
            return TransferPart(name: item.name, detail: String(localized: "Stopped"))
        case .failed(_, let message):
            return TransferPart(
                name: item.name, detail: withoutPath(message: message, name: item.name), isProblem: true)
        case .done(_, let problems):
            guard let first = problems.first else {
                return TransferPart(name: item.name, detail: String(localized: "Done"))
            }
            return TransferPart(
                name: item.name, detail: Words.problems(first.message, count: problems.count), isProblem: true)
        }
    }

    private mutating func fill(_ files: TransferFiles, of folder: Transfer.Item, most: Int) {
        let current = files.current.map { file in
            TransferPart(
                name: file.path, detail: Words.bytes(file.done, of: file.size),
                progress: file.size > 0 ? min(1, Double(file.done) / Double(file.size)) : nil)
        }
        let problems = files.problems.map { problem in
            TransferPart(
                name: problem.path, detail: withoutPath(message: problem.message, name: problem.path), isProblem: true)
        }
        let done = files.done.map { TransferPart(name: $0, detail: String(localized: "Done")) }
        parts = Array((current + problems + done).prefix(most))
        others = max(0, Int(clamping: folder.totals?.files ?? 0) - parts.count)
    }
}

extension TransferState {
    fileprivate var rank: Int {
        switch self {
        case .running: 0
        case .failed: 1
        case .done(_, let problems): problems.isEmpty ? 3 : 1
        case .waiting, .interrupted: 2
        case .skipped, .cancelled: 3
        }
    }
}
