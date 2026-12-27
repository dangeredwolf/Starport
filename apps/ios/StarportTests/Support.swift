import StarportCore
import Testing
import UIKit

@testable import Starport

/// All tests that show something belong in here. They share one screen, so they run one after another.
@Suite(.serialized)
enum AppTests {}

/// A real OpenSSH server, serving the folder `files`. It runs on the Mac; see `test-server.sh`.
final class TestServer {
    private static let place = "/tmp/starport-ios-tests/"

    let root: URL
    let files: URL
    let port: UInt16
    let user: String
    let key: PrivateKey
    /// The line that says that this server is known already.
    let knownHost: String

    init(keyIsAccepted: Bool = true) throws {
        func read(_ name: String) throws -> String {
            try String(contentsOfFile: Self.place + name, encoding: .utf8).trimmingCharacters(in: .newlines)
        }
        port = try #require(UInt16(try read("port")), "The scheme did not start the server.")
        user = try read("user")
        key = PrivateKey(name: "Test Key", text: try read(keyIsAccepted ? "key" : "other-key") + "\n")
        knownHost = "[127.0.0.1]:\(port) \(try read("host.pub"))\n"
        root = URL(filePath: Self.place + UUID().uuidString.prefix(8)).resolvingSymlinksInPath()
        files = root.appending(path: "files")
        try FileManager.default.createDirectory(at: files, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: root) }

    var saved: SavedServer {
        SavedServer(name: "Test Server", host: "127.0.0.1", port: port, user: user, folder: files.path)
    }
}

struct MemoryKeys: KeyStorage {
    var keys: [PrivateKey] = []

    func load() -> [PrivateKey] { keys }
    func save(_ key: PrivateKey) {}
    func remove(_ id: UUID) {}
}

/// The real app in a real window, with a server to use it on.
final class TestApp {
    let server: TestServer
    let context: AppContext
    let secrets = MemorySecrets()
    let main: MainViewController
    let window: UIWindow
    let saved: SavedServer

    init(_ server: TestServer, isKnown: Bool = true, hasKey: Bool = true, isSaved: Bool = true) async throws {
        self.server = server
        // Waiting for them is most of what these tests would do.
        UIView.setAnimationsEnabled(false)
        Preferences.store = UserDefaults(suiteName: "StarportTests")!
        Preferences.store.removePersistentDomain(forName: "StarportTests")
        Preferences.open(nil)
        let folder = server.root.appending(path: "support")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        if isKnown {
            try server.knownHost.write(to: folder.appending(path: "known_hosts"), atomically: true, encoding: .utf8)
        }
        let dialogs = QuestionDialogs()
        context = AppContext(
            folder: folder, secrets: secrets, keys: MemoryKeys(keys: hasKey ? [server.key] : []), dialogs: dialogs)
        saved = server.saved
        if isSaved { try context.servers.save(saved) }
        main = MainViewController(app: context)
        var found: UIWindowScene?
        try await eventually("there is a screen") {
            found = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first {
                $0.activationState == .foregroundActive
            }
            return found != nil
        }
        window = UIWindow(windowScene: found!)
        window.rootViewController = main
        window.makeKeyAndVisible()
        dialogs.host = { [weak main] in main }
    }

    deinit {
        MainActor.assumeIsolated {
            context.connections.all.forEach(context.connections.close)
            window.isHidden = true
            window.rootViewController = nil
        }
    }

    var folder: FolderViewController {
        get throws { try #require(main.folders.topViewController as? FolderViewController) }
    }

    var names: [String] {
        get throws { try folder.source.snapshot().itemIdentifiers.map { String(decoding: $0.name, as: UTF8.self) } }
    }

    func open(_ path: String? = nil) async throws {
        main.open(saved, folder: path.map { RemotePath(server.files.appending(path: $0).path) })
        try await ready()
    }

    func ready() async throws {
        try await eventually("the folder is shown") {
            let browser = try folder.browser
            if case .failed(let error) = browser.state { throw error }
            if case .ready = browser.state { return !browser.isLoading }
            return false
        }
    }

    func item(_ name: String, kind: EntryKind? = nil) throws -> FileItem {
        let names = try names
        let raw = Data(name.utf8)
        let match = try folder.shown.values.first { $0.rawName == raw && (kind == nil || $0.kind == kind) }
        return try #require(match, "no \(name) in \(names)")
    }

    /// What is on top of everything else, once it is there and has settled.
    func presented<T: UIViewController>(_ type: T.Type) async throws -> T {
        var found: T?
        try await eventually("a \(type) appears") {
            let top = main.topmost
            found = top as? T ?? (top as? UINavigationController)?.topViewController as? T
            return found != nil && !top.isBeingPresented && !top.isBeingDismissed
        }
        return found!
    }

    func question() async throws -> QuestionViewController { try await presented(QuestionViewController.self) }

    func answer(_ choice: Int?, text: String = "", isOn: Bool = false) async throws {
        let question = try await question()
        question.finish(Answer(choice: choice, text: text, isOn: isOn))
        try await eventually("the question goes away") { question.presentingViewController == nil }
    }

    func press(_ title: String, text: String? = nil) async throws {
        let alert = try await presented(UIAlertController.self)
        if let text, let field = alert.textFields?.first {
            field.text = text
            field.sendActions(for: .editingChanged)
        }
        let action = try #require(alert.actions.first { $0.title == title }, "no “\(title)” in \(alert.actions.map(\.title))")
        #expect(action.isEnabled)
        typealias Handler = @convention(block) (UIAlertAction) -> Void
        let handler = action.value(forKey: "handler").map { unsafeBitCast($0 as AnyObject, to: Handler.self) }
        await withCheckedContinuation { alert.dismiss(animated: false, completion: $0.resume) }
        handler?(action)
    }
}

// What tests that both apps have in common need.
extension TestApp {
    static func start(_ files: [String: String] = [:], isKnown: Bool = true) async throws -> TestApp {
        let server = try TestServer()
        for (name, contents) in files { try server.add(name, contents) }
        return try await TestApp(server, isKnown: isKnown)
    }

    var listed: [String] { get throws { try names } }

    /// Another app for the same server, with somebody else to ask.
    func context(asking dialogs: any Dialogs) -> AppContext {
        // With what is known about the server.
        AppContext(folder: context.folder, secrets: secrets, keys: MemoryKeys(keys: [server.key]), dialogs: dialogs)
    }

    /// Whether nothing is being asked.
    var isUndisturbed: Bool { main.presentedViewController == nil }
}
