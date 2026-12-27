import AppKit
import Quartz
import StarportCore
import Testing

@testable import Starport

extension AppTests {
    /// The panel itself stays closed, to not get in the way of whoever is using this Mac.
    @Suite struct QuickLooking {
        /// Selects files and has them previewed.
        private func look(at names: String..., in app: TestApp) throws {
            let rows = try names.map { app.files.outline.row(forItem: try app.node($0)) }
            app.files.outline.selectRowIndexes(IndexSet(rows), byExtendingSelection: false)
            app.controller.quickLook.begin(QLPreviewPanel.shared())
        }

        /// The file that the panel gets, once it does.
        private func shown(_ name: String, in app: TestApp) async throws -> URL {
            let quickLook = app.controller.quickLook
            try await eventually("“\(name)” is shown") {
                if case .failed(let error) = quickLook.current?.state { throw error }
                return quickLook.current?.previewItemTitle == name && quickLook.current?.previewItemURL != nil
            }
            return try #require(quickLook.current?.previewItemURL)
        }

        private func isTooLarge(_ app: TestApp) -> Bool {
            if case .tooLarge = app.controller.quickLook.current?.state { true } else { false }
        }

        @Test func followsTheSelection() async throws {
            let app = try await app(["a.txt": "one", "b.txt": "two"])
            try look(at: "a.txt", in: app)
            let first = try await shown("a.txt", in: app)
            #expect(try String(contentsOf: first, encoding: .utf8) == "one")
            #expect(app.context.transfers.transfers.isEmpty)
            #expect(app.context.edits.edits.isEmpty)
            // Changes to it would be lost.
            #expect(!FileManager.default.isWritableFile(atPath: first.path))

            try app.select("b.txt")
            let second = try await shown("b.txt", in: app)
            #expect(try String(contentsOf: second, encoding: .utf8) == "two")
            // Going back takes no download.
            try app.select("a.txt")
            #expect(try await shown("a.txt", in: app) == first)

            app.controller.quickLook.end()
            #expect(app.controller.quickLook.current == nil)
            app.context.previews.removeAll()
            #expect(!FileManager.default.fileExists(atPath: first.path))
        }

        @Test func aNewVersionIsDownloadedAgain() async throws {
            let app = try await app(["a.txt": "one"])
            try look(at: "a.txt", in: app)
            let old = try await shown("a.txt", in: app)
            try app.server.add("a.txt", "a longer one")
            app.controller.refresh(nil)
            try await eventually("the new version is shown") {
                let file = app.controller.quickLook.current?.previewItemURL
                return try file != old && file.map { try String(contentsOf: $0, encoding: .utf8) } == "a longer one"
            }
        }

        @Test func largeFilesAreOnlyDownloadedWhenAskedTo() async throws {
            let app = try await app(["large.txt": String(repeating: "x", count: 2000), "small.txt": "x"])
            Preferences.previewLimit = 1000
            // The listing only tells how long the link itself is.
            try FileManager.default.createSymbolicLink(
                atPath: app.server.files.appending(path: "link.txt").path, withDestinationPath: "large.txt")
            app.controller.refresh(nil)
            try await eventually("the link shows up") { app.rows.contains("link.txt") }
            let message = app.controller.quickLook.message

            try look(at: "large.txt", in: app)
            #expect(isTooLarge(app))
            #expect(!message.isHidden)
            message.onAction()
            let file = try await shown("large.txt", in: app)
            #expect(try Data(contentsOf: file).count == 2000)
            #expect(message.isHidden)

            try app.select("link.txt")
            try await eventually("the link turns out to be too large") { isTooLarge(app) }
            #expect(!message.isHidden)
            try app.select("small.txt")
            _ = try await shown("small.txt", in: app)
            #expect(message.isHidden)
        }

        @Test func whatCannotBePreviewedIsExplained() async throws {
            let app = try await app(["folder/x": "", "gone.txt": "x"])
            let message = app.controller.quickLook.message
            try look(at: "folder", in: app)
            #expect(!message.isHidden)

            try FileManager.default.removeItem(at: app.server.files.appending(path: "gone.txt"))
            try app.select("gone.txt")
            try await eventually("it fails") {
                if case .failed = app.controller.quickLook.current?.state { true } else { false }
            }
            #expect(!message.isHidden)
            try app.server.add("gone.txt", "back")
            message.onAction()
            let file = try await shown("gone.txt", in: app)
            #expect(try String(contentsOf: file, encoding: .utf8) == "back")
        }

        @Test func linksToFoldersAreNotFiles() async throws {
            let app = try await app(["folder/x": ""])
            try FileManager.default.createSymbolicLink(
                atPath: app.server.files.appending(path: "link").path, withDestinationPath: "folder")
            app.controller.refresh(nil)
            try await eventually("the link shows up") { app.rows.contains("link") }
            try look(at: "link", in: app)
            try await eventually("it turns out to be a folder") {
                if case .unavailable = app.controller.quickLook.current?.state { true } else { false }
            }
        }

        @Test func comingBackToADownloadStartsItAgain() async throws {
            let app = try await app(["large": "", "small": "x"])
            // Takes no space on the disk, but some time to send.
            let large = try FileHandle(forWritingTo: app.server.files.appending(path: "large"))
            try large.truncate(atOffset: 2_000_000_000)
            try large.close()
            Preferences.previewLimit = .max
            app.controller.refresh(nil)
            try await eventually("the size is known") { try app.node("large").item.size == 2_000_000_000 }

            let quickLook = app.controller.quickLook
            func isLoading() -> Bool {
                if case .loading = quickLook.current?.state { quickLook.current?.item.name == "large" } else { false }
            }
            try look(at: "large", in: app)
            for _ in 0..<5 {
                try await eventually("the download starts") { isLoading() }
                try app.select("small")
                try await eventually("it stops") { quickLook.current?.item.name == "small" }
                try app.select("large")
            }
            try await eventually("the download starts") { isLoading() }
            // The one before that ends only now, and is not to be mistaken for it.
            try await Task.sleep(for: .milliseconds(200))
            #expect(isLoading())
        }

        /// Quick Look has nothing but an icon to show for any of these.
        @Test func textIsShownWhateverItIsCalled() async throws {
            let names = [".env", "Dockerfile", "app.ts", "config.yml", "nginx.conf", "server.key", "style.css"]
            let app = try await app(Dictionary(uniqueKeysWithValues: names.map { ($0, "a: 1\n") }))
            Preferences.showsHiddenFiles = true
            try look(at: names[0], in: app)
            for name in names {
                try app.select(name)
                #expect(try await shown(name, in: app).lastPathComponent == "\(name).txt")
            }
            #expect(FilePreview.isShown("a.svg") && FilePreview.isShown("a.csv") && FilePreview.isShown("a.pdf"))
        }

        @Test func filesPassedOnTheWayAreNotDownloaded() async throws {
            let names = (10..<40).map { "\($0).txt" }
            let app = try await app(Dictionary(uniqueKeysWithValues: names.map { ($0, $0) }))
            try look(at: names[0], in: app)
            _ = try await shown(names[0], in: app)
            var passed: [FilePreview] = []
            for name in names.dropFirst() {
                try app.select(name)
                try await Task.sleep(for: .milliseconds(5))
                if let current = app.controller.quickLook.current { passed.append(current) }
            }
            _ = try await shown(names.last!, in: app)
            #expect(passed.count { $0.previewItemURL != nil } <= 2)
        }

        @Test func theCacheKeepsWhatWasUsedLast() throws {
            let cache = PreviewCache()
            cache.capacity = 25
            let server = SavedServer(name: "", host: "test")
            func key(_ name: String, modified: Date? = .distantPast) -> FilePreview.Key {
                let item = FileItem(entry(name, size: 10, modified: modified))
                return FilePreview.Key(server: server, path: RemotePath("/\(name)"), item: item)
            }
            func keep(_ key: FilePreview.Key) throws {
                let file = try cache.makeFolder().appending(path: key.item.name)
                try Data(count: 10).write(to: file)
                cache.keep(file, for: key)
            }
            try keep(key("a"))
            try keep(key("b"))
            #expect(cache.file(for: key("a")) != nil)
            try keep(key("c"))
            #expect(cache.file(for: key("b")) == nil)
            #expect(cache.file(for: key("a")) != nil && cache.file(for: key("c")) != nil)
            // Without a date, there is no telling whether it is still the same.
            try keep(key("d", modified: nil))
            #expect(cache.file(for: key("d", modified: nil)) == nil)
        }
    }
}
