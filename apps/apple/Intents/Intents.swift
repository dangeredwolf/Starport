import AppIntents
import StarportCore
import UniformTypeIdentifiers

struct OpenServer: OpenIntent {
    static let title: LocalizedStringResource = "Open Server"
    static let description = IntentDescription("Shows the files on a server in Starport.")

    @Parameter(title: "Server") var target: ServerEntity
    @Parameter(
        title: "Folder",
        description: "Such as “/var/www” or “logs”. Relative paths start in the server’s default folder.")
    var folder: String?

    @Dependency var support: ShortcutSupport

    static var parameterSummary: some ParameterSummary {
        Summary("Open \(\.$target)") { \.$folder }
    }

    @MainActor
    func perform() async throws -> some IntentResult {
        try await support.open(target.id, folder: folder)
        return .result()
    }
}

struct UploadFiles: AppIntent, ProgressReportingIntent {
    static let title: LocalizedStringResource = "Upload Files"
    static let description = IntentDescription(
        "Copies files to a folder on a server, and tells their paths there.", resultValueName: "Paths")

    @Parameter(title: "Files", supportedTypeIdentifiers: ["public.item"], inputConnectionBehavior: .connectToPreviousIntentResult)
    var files: [IntentFile]
    @Parameter(title: "Server") var server: ServerEntity
    @Parameter(
        title: "Folder",
        description: "Such as “/var/www” or “logs”. Relative paths start in the server’s default folder.")
    var folder: String?
    @Parameter(title: "If the Name Is Taken", default: .keepBoth) var ifExists: IfExists

    @Dependency var support: ShortcutSupport

    static var parameterSummary: some ParameterSummary {
        Summary("Upload \(\.$files) to \(\.$server)") {
            \.$folder
            \.$ifExists
        }
    }

    @MainActor
    func perform() async throws -> some IntentResult & ReturnsValue<[String]> {
        try await withoutTimeLimit { try await transfer() }
    }

    @MainActor
    func transfer() async throws -> some IntentResult & ReturnsValue<[String]> {
        let staging = try Staging()
        let progress = progress
        var sources: [URL] = []
        for file in files { sources.append(try await file.copy(to: staging)) }
        let paths = try await support.upload(
            sources, to: folder, on: server.id, existing: ifExists.existing, progress: progress.show)
        return .result(value: paths.map(\.text))
    }
}

struct DownloadFile: AppIntent, ProgressReportingIntent {
    static let title: LocalizedStringResource = "Download File"
    static let description = IntentDescription("Gets a file from a server.", resultValueName: "File")

    @Parameter(
        title: "Path",
        description: "Such as “/var/www/index.html” or “notes.txt”. Relative paths start in the server’s default folder.")
    var path: String
    @Parameter(title: "Server") var server: ServerEntity

    @Dependency var support: ShortcutSupport

    static var parameterSummary: some ParameterSummary {
        Summary("Download \(\.$path) from \(\.$server)")
    }

    @MainActor
    func perform() async throws -> some IntentResult & ReturnsValue<IntentFile> {
        try await withoutTimeLimit { try await transfer() }
    }

    @MainActor
    func transfer() async throws -> some IntentResult & ReturnsValue<IntentFile> {
        let progress = progress
        let file = try await support.download(path, from: server.id, progress: progress.show)
        var result = IntentFile(fileURL: file, filename: file.lastPathComponent)
        result.removedOnCompletion = true
        return .result(value: result)
    }
}

struct ListFolder: AppIntent {
    static let title: LocalizedStringResource = "List Folder on Server"
    static let description = IntentDescription("Tells what is in a folder on a server.", resultValueName: "Items")

    @Parameter(
        title: "Folder",
        description: "Such as “/var/www” or “logs”. Relative paths start in the server’s default folder.")
    var folder: String?
    @Parameter(title: "Server") var server: ServerEntity
    @Parameter(title: "Include Hidden Files", default: false) var includesHidden: Bool

    @Dependency var support: ShortcutSupport

    static var parameterSummary: some ParameterSummary {
        Summary("List \(\.$folder) on \(\.$server)") { \.$includesHidden }
    }

    @MainActor
    func perform() async throws -> some IntentResult & ReturnsValue<[RemoteItemEntity]> {
        let items = try await support.list(server.id, folder: folder, hidden: includesHidden)
        return .result(value: items.map { RemoteItemEntity($0.path, $0.item) })
    }
}

struct MakeFolder: AppIntent {
    static let title: LocalizedStringResource = "Create Folder on Server"
    static let description = IntentDescription(
        "Creates a folder on a server, unless it is there already, and tells its path.", resultValueName: "Path")

    @Parameter(
        title: "Path",
        description: "Such as “/backups/today” or “today”. Relative paths start in the server’s default folder.")
    var path: String
    @Parameter(title: "Server") var server: ServerEntity

    @Dependency var support: ShortcutSupport

    static var parameterSummary: some ParameterSummary {
        Summary("Create folder \(\.$path) on \(\.$server)")
    }

    @MainActor
    func perform() async throws -> some IntentResult & ReturnsValue<String> {
        .result(value: try await support.makeFolder(path, on: server.id).text)
    }
}

struct StarportShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: OpenServer(),
            phrases: ["Open \(\.$target) in \(.applicationName)", "Connect to \(\.$target) with \(.applicationName)"],
            shortTitle: "Open Server", systemImageName: "server.rack")
        AppShortcut(
            intent: UploadFiles(),
            phrases: ["Upload files with \(.applicationName)", "Upload to \(\.$server) with \(.applicationName)"],
            shortTitle: "Upload Files", systemImageName: "square.and.arrow.up")
    }
}

// MARK: Long work

// Otherwise, the system gives shortcuts half a minute.
@available(macOS 27, iOS 27, *) extension UploadFiles: LongRunningIntent {}
@available(macOS 27, iOS 27, *) extension DownloadFile: LongRunningIntent {}

nonisolated extension ProgressReportingIntent {
    @MainActor
    fileprivate func withoutTimeLimit<T: Sendable>(_ work: @escaping @MainActor () async throws -> T) async throws -> T {
        if #available(macOS 27, iOS 27, *), let long = self as? any LongRunningIntent {
            return try await long.performBackgroundTask(operation: work)
        }
        return try await work()
    }
}

nonisolated extension Progress {
    fileprivate func show(_ totals: Totals) {
        guard totals.counted, totals.files > 0 else { return }
        // Many tiny files take their time without moving many bytes.
        let isBig = totals.bytes > 1_000_000
        totalUnitCount = Int64(clamping: isBig ? totals.bytes : totals.files)
        completedUnitCount = Int64(clamping: isBig ? totals.bytesDone : totals.filesDone)
    }
}

nonisolated extension IntentFile {
    /// Under the name that it goes by.
    fileprivate func copy(to staging: Staging) async throws -> URL {
        let name = (filename as NSString).lastPathComponent
        if let fileURL { return try await staging.take(fileURL, name: name) }
        return try await staging.take(data, name: name)
    }
}
