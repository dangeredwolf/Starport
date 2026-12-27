import FileProvider
import StarportCore
import Testing
import UIKit

@testable import Starport

extension AppTests {
    /// Goes all the way through the system: what other apps do with files arrives at the server, by way of
    /// the extension, which runs in a process of its own.
    @Suite struct FilesApp {
        @Test func otherAppsWorkWithFilesOnTheServer() async throws {
            let server = try TestServer()
            try server.add("notes.txt", "from the server")
            try server.add("folder/deep.txt", "deep")
            try server.add("shared.txt", "original")

            // The real places, as the extension knows no others.
            let group = try #require(AppGroup.name)
            Preferences.store = AppGroup.defaults
            let context = AppContext(
                folder: AppGroup.folder, secrets: Keychain(group: group), keys: KeychainKeys(group: group),
                dialogs: SilentDialogs())
            let hosts = AppGroup.folder.appending(path: "known_hosts")
            let before = try? Data(contentsOf: hosts)
            try ((before ?? Data()) + Data(server.knownHost.utf8)).write(to: hosts)
            let key = try context.keys.add(server.key.text, name: "Test \(UUID().uuidString)")
            var saved = server.saved
            saved.name = "Test \(UUID().uuidString.prefix(8))"
            try context.servers.save(saved)
            let files = FilesIntegration(app: context)
            func cleanUp() async throws {
                context.connections.all.forEach(context.connections.close)
                try context.servers.remove(saved.id)
                try context.keys.remove(key)
                try before.map { try $0.write(to: hosts) } ?? FileManager.default.removeItem(at: hosts)
                try await eventually("the server is gone from the Files app") {
                    try await domain(of: saved) == nil
                }
            }
            do {
                try await use(server, saved, context)
            } catch {
                try? await cleanUp()
                throw error
            }
            try await cleanUp()
            withExtendedLifetime(files) {}
        }

        private func domain(of server: SavedServer) async throws -> NSFileProviderDomain? {
            try await NSFileProviderManager.domains().first { $0.identifier.rawValue == server.id.uuidString }
        }

        private func use(_ server: TestServer, _ saved: SavedServer, _ context: AppContext) async throws {
            #expect(try await domain(of: saved) == nil)
            // Once it was reached, it is there for others, too.
            let connection = try context.connections.open(saved)
            _ = try await connection.contents(of: RemotePath(server.files.path))
            var found: NSFileProviderDomain?
            try await eventually("the server appears in the Files app") {
                found = try await domain(of: saved)
                return found != nil
            }
            let domain = try #require(found)
            #expect(domain.displayName == saved.name)
            guard domain.userEnabled else {
                try Test.cancel("Starport is turned off in the Files app of this simulator. Turn it on there first.")
            }
            let manager = try #require(NSFileProviderManager(for: domain))
            var root = URL(filePath: "/")
            try await eventually("there is a folder for it", within: .seconds(30)) {
                do { root = try await manager.getUserVisibleURL(for: .rootContainer) } catch { return false }
                return true
            }
            let isScoped = root.startAccessingSecurityScopedResource()
            defer { if isScoped { root.stopAccessingSecurityScopedResource() } }

            // Looking around.
            try await eventually("the files are listed", within: .seconds(30)) {
                try await Other.list(root).sorted() == ["folder", "notes.txt", "shared.txt"]
            }
            #expect(try await Other.read(root.appending(path: "notes.txt")) == "from the server")
            #expect(try await Other.list(root.appending(path: "folder")) == ["deep.txt"])

            // Saving.
            try await Other.write("from another app", to: root.appending(path: "notes.txt"))
            try await eventually("the change arrives", within: .seconds(30)) {
                try server.read("notes.txt") == "from another app"
            }
            try await Other.write("new", to: root.appending(path: "folder/new.txt"))
            try await eventually("the new file arrives", within: .seconds(30)) { server.exists("folder/new.txt") }
            #expect(try server.read("folder/new.txt") == "new")

            // Somebody else changes something. The app notices, and tells.
            try server.add("notes.txt", "from somebody else")
            connection.changed(RemotePath(server.files.path))
            try await eventually("the new version is here", within: .seconds(30)) {
                try await Other.read(root.appending(path: "notes.txt")) == "from somebody else"
            }

            // Both at once. Nothing is lost.
            #expect(try await Other.read(root.appending(path: "shared.txt")) == "original")
            try server.add("shared.txt", "theirs")
            try await Other.write("mine", to: root.appending(path: "shared.txt"))
            try await eventually("both are there", within: .seconds(30)) { server.exists("shared 2.txt") }
            #expect(try server.read("shared.txt") == "theirs")
            #expect(try server.read("shared 2.txt") == "mine")

            // Moving and deleting.
            try await Other.move(root.appending(path: "notes.txt"), to: root.appending(path: "folder/moved.txt"))
            try await eventually("it has moved", within: .seconds(30)) {
                server.exists("folder/moved.txt") && !server.exists("notes.txt")
            }
            try await Other.delete(root.appending(path: "folder"))
            try await eventually("it is deleted", within: .seconds(30)) { !server.exists("folder") }
        }
    }
}

private nonisolated enum Other {
    private static func coordinate<T>(
        _ work: (NSFileCoordinator, NSErrorPointer, (() throws -> T) -> Void) -> Void
    ) throws -> T {
        var failure: NSError?
        var result: Result<T, any Error>?
        work(NSFileCoordinator(), &failure) { body in result = Result { try body() } }
        if let failure { throw failure }
        return try result!.get()
    }

    @concurrent
    static func list(_ folder: URL) async throws -> [String] {
        try coordinate { coordinator, failure, access in
            coordinator.coordinate(readingItemAt: folder, error: failure) { url in
                // The system adds a trash of its own, which the server does not hear of.
                access { try FileManager.default.contentsOfDirectory(atPath: url.path).filter { $0 != ".Trash" } }
            }
        }
    }

    @concurrent
    static func read(_ file: URL) async throws -> String {
        try coordinate { coordinator, failure, access in
            coordinator.coordinate(readingItemAt: file, error: failure) { url in
                access { try String(contentsOf: url, encoding: .utf8) }
            }
        }
    }

    @concurrent
    static func write(_ text: String, to file: URL) async throws {
        try coordinate { coordinator, failure, access in
            coordinator.coordinate(writingItemAt: file, options: .forReplacing, error: failure) { url in
                access { try text.write(to: url, atomically: true, encoding: .utf8) }
            }
        }
    }

    @concurrent
    static func move(_ file: URL, to target: URL) async throws {
        try coordinate { coordinator, failure, access in
            coordinator.coordinate(
                writingItemAt: file, options: .forMoving, writingItemAt: target, options: .forReplacing, error: failure
            ) { from, to in access { try FileManager.default.moveItem(at: from, to: to) } }
        }
    }

    @concurrent
    static func delete(_ file: URL) async throws {
        try coordinate { coordinator, failure, access in
            coordinator.coordinate(writingItemAt: file, options: .forDeleting, error: failure) { url in
                access { try FileManager.default.removeItem(at: url) }
            }
        }
    }
}
