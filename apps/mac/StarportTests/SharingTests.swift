import AppKit
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    /// Files that come from the Share menu, or were dropped on the icon in the Dock.
    @Suite struct Sharing {
        private func local(_ app: TestApp, _ name: String) throws -> URL {
            let file = app.server.root.appending(path: name)
            try name.write(to: file, atomically: true, encoding: .utf8)
            return file
        }

        private func text(_ bar: OfferBar) -> String {
            bar.view.subviews.compactMap { ($0 as? NSTextField)?.stringValue }.joined()
        }

        @Test func sharedFilesWaitForAPlace() async throws {
            let app = try await TestApp.start(["sub/x": ""])
            let file = try local(app, "report.pdf")
            app.controller.offer([file])
            let bar = try #require(app.controller.offer)
            #expect(!bar.accept.isEnabled)
            #expect(text(bar) == "To upload “report.pdf”, open the folder where it should go.")

            try await app.open("sub")
            #expect(bar.accept.isEnabled)
            #expect(text(bar) == "Upload “report.pdf” to “sub”?")
            #expect(app.context.transfers.transfers.isEmpty)
            bar.accept.performClick(nil)
            try await app.transfersEnd()
            #expect(try app.server.read("sub/report.pdf") == "report.pdf")
            #expect(app.controller.offer == nil)
            #expect(app.window.titlebarAccessoryViewControllers.isEmpty)
        }

        /// Otherwise it tells the user that Starport cannot open them.
        @Test func macOSLetsAnyFileThrough() async throws {
            let server = try await TestServer()
            for name in ["a.txt", "LICENSE", "odd.weirdext", "folder/x"] { try server.add(name) }
            for name in ["a.txt", "LICENSE", "odd.weirdext", "folder"] {
                var isAccepted: DarwinBoolean = false
                let file = server.files.appending(path: name)
                LSCanURLAcceptURL(file as CFURL, Bundle.main.bundleURL as CFURL, .viewer, [], &isAccepted)
                #expect(isAccepted.boolValue, "\(name)")
            }
        }

        @Test func moreFilesJoinThoseThatWait() async throws {
            let app = try await TestApp.start()
            try await app.open()
            let files = try [local(app, "a.txt"), local(app, "b.txt")]
            app.controller.offer([files[0]])
            app.controller.offer(files)
            let bar = try #require(app.controller.offer)
            #expect(bar.files == files)
            #expect(app.window.titlebarAccessoryViewControllers == [bar])
            bar.decline.performClick(nil)
            #expect(app.controller.offer == nil)
            #expect(app.context.transfers.transfers.isEmpty)
        }

        @Test func shareStagedFilesAreClaimedAndCleanedUpAfterDeclineOrUpload() async throws {
            let app = try await TestApp.start(["sub/x": ""])
            let shareRoot = app.server.root.appending(path: "ShareStaging")
            let batchDir = shareRoot.appending(path: UUID().uuidString)
            let fileDir = batchDir.appending(path: UUID().uuidString)
            try FileManager.default.createDirectory(at: fileDir, withIntermediateDirectories: true)
            let staged = fileDir.appending(path: "photo.png")
            try Data("img".utf8).write(to: staged)
            let real = try local(app, "keep.txt")

            // In here, so that nothing but the offer keeps the copy.
            let stagedCopy = {
                let (claimed, baggage) = Staging.claimShared([staged, real], from: [shareRoot])
                #expect(baggage != nil)
                #expect(claimed.count == 2)
                #expect(claimed[0] != staged)
                #expect(claimed[1] == real)
                app.controller.offer(claimed, baggage: baggage)
                return claimed[0]
            }()
            #expect(!FileManager.default.fileExists(atPath: batchDir.path))
            #expect(stagedCopy.lastPathComponent == "photo.png")
            #expect(FileManager.default.fileExists(atPath: stagedCopy.path))

            // Declining removes the claimed staged copy without touching the real user file.
            app.controller.offer?.decline.performClick(nil)
            #expect(app.controller.offer == nil)
            try await eventually("the copy is gone") { !FileManager.default.fileExists(atPath: stagedCopy.path) }
            #expect(FileManager.default.fileExists(atPath: real.path))

            // Accepting hands baggage to the transfer and removes it once the upload completes.
            try await app.open("sub")
            let batchDir2 = shareRoot.appending(path: UUID().uuidString)
            let fileDir2 = batchDir2.appending(path: UUID().uuidString)
            try FileManager.default.createDirectory(at: fileDir2, withIntermediateDirectories: true)
            let staged2 = fileDir2.appending(path: "shot.png")
            try Data("shot".utf8).write(to: staged2)
            let adopted: URL = {
                let (files, bag) = Staging.claimShared([staged2], from: [shareRoot])
                app.controller.offer(files, baggage: bag)
                return files[0]
            }()
            #expect(FileManager.default.fileExists(atPath: adopted.path))
            app.controller.offer?.accept.performClick(nil)
            try await app.transfersEnd()
            #expect(try app.server.read("sub/shot.png") == "shot")
            try await eventually("the copy is gone") { !FileManager.default.fileExists(atPath: adopted.path) }
        }
    }
}
