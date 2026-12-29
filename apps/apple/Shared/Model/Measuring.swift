import Foundation
import StarportCore

// How large files and folders are, with everything in them. The core adds that up next to everything else.

nonisolated extension Session {
    /// Runs from the start, until it is ended.
    func measure(_ files: [(path: RemotePath, item: FileItem)]) -> Measure {
        measure(items: files.map { MeasuredItem(path: $0.path, kind: $0.item.kind, size: $0.item.size) })
    }
}

nonisolated extension Measure {
    /// Waits for something newer than `totals`, for as long as it takes.
    func changed(after totals: MeasuredTotals) async throws -> MeasuredTotals {
        try await cancellable { try await changed(revision: totals.revision, cancellation: $0) }
    }
}

nonisolated extension MeasuredTotals {
    /// `nil` if there is nothing that has a size, or if the server does not say.
    func sizeText(of items: [FileItem]) -> String? {
        if items.count == 1, items[0].kind == .symlink { return nil }
        if files > 0, unknown == files { return nil }
        if isRunning, files == 0 { return String(localized: "Calculating…", comment: "The size of a folder") }
        return Int64(clamping: bytes).formatted(.byteCount(style: .file))
    }

    /// The same to the byte, unless it is that already.
    func exactSizeText(of items: [FileItem]) -> String? {
        guard bytes >= 1000, sizeText(of: items) != nil else { return nil }
        return String(localized: "\(bytes.formatted()) bytes")
    }

    /// How much there is in `items`. `nil` if it is a single file.
    func contentsText(of items: [FileItem]) -> String? {
        if items.count == 1, !items[0].isFolder { return nil }
        return [Words.files(files), Words.folders(folders)].formatted(.list(type: .and, width: .narrow))
    }

    /// Why there may be more than that.
    func warning(of items: [FileItem]) -> String? {
        if let failure, failure.kind != .cancelled {
            return String(localized: "The size couldn't be calculated: \(failure.message)")
        }
        if missed > 0 { return Words.notOpened(missed) }
        return unknown > 0 && sizeText(of: items) != nil ? Words.withoutSize(unknown) : nil
    }
}
