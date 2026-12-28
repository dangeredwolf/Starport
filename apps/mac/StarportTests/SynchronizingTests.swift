import Foundation
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    @Suite struct Synchronizing {
        @Test func foldersBecomeTheSame() async throws {
            let app = try await app(["there.txt": "theirs", "clash.txt": "their version"])
            let local = app.server.root.appending(path: "local")
            try FileManager.default.createDirectory(at: local, withIntermediateDirectories: true)
            for (name, text) in ["here.txt": "mine", "clash.txt": "mine"] {
                try text.write(to: local.appending(path: name), atomically: true, encoding: .utf8)
            }
            let session = try #require(app.browser.connection).session
            let folder = RemotePath(app.server.files.path)
            let storage = app.server.path("Syncs.db")
            let pair = SyncPair(
                storage: storage, first: .here(path: local.path),
                second: .there(session: session, folder: folder))
            let options = SyncOptions(mode: .both, conflicts: .leave, excludes: [], trustsSize: false)

            let plan = try await pair.compare(options: options, cancellation: Cancellation())
            #expect(plan.summary().conflicts == 1)
            let clash = try #require(plan.steps().firstIndex { $0.name == "clash.txt" })
            plan.resolve(step: UInt32(clash), keep: .first)
            let report = try await plan.apply(cancellation: Cancellation())

            #expect(report.copied == 3 && report.problems.isEmpty)
            #expect(try app.server.read("here.txt") == "mine")
            #expect(try app.server.read("clash.txt") == "mine")
            #expect(try String(contentsOf: local.appending(path: "there.txt"), encoding: .utf8) == "theirs")
            #expect(try await lastSyncedFolder(storage: storage, session: session, folder: folder) == local.path)
        }
    }
}
