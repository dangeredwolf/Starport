import AppKit
import StarportCore
import UniformTypeIdentifiers

/// Finds the right app for a file.
///
/// That is not always what Finder would use. Double-clicking `index.html` on a server is meant to
/// change it, and a browser is no help with that.
enum Editors {
    // MARK: Preferences

    /// By file name extension, which may be empty.
    private static let key = "EditorsByExtension"

    /// What the user chose to always open such files with.
    static func chosen(for file: String) -> URL? {
        let id = Preferences.store.dictionary(forKey: key)?[fileExtension(of: file)] as? String
        return id.flatMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:))
    }

    static func choose(_ app: URL?, for file: String) {
        var choices = Preferences.store.dictionary(forKey: key) ?? [:]
        choices[fileExtension(of: file)] = app.flatMap { Bundle(url: $0)?.bundleIdentifier }
        Preferences.store.set(choices, forKey: key)
    }

    private static func installed(_ id: String?) -> URL? {
        id.flatMap(NSWorkspace.shared.urlForApplication(withBundleIdentifier:))
    }

    /// What the user wants for all text that they have not chosen something else for.
    static var preferredTextEditor: URL? { installed(Preferences.settings.textEditor) }

    /// What to use for text if they do not.
    static var usualTextEditor: URL? { bestTextEditor() }

    /// What people edit text with, as opposed to everything that can show some.
    static var suggestedTextEditors: [URL] { unique(Array(textEditors)) }

    static var folderEditor: URL? { installed(Preferences.settings.folderEditor) ?? folderEditors.first }

    /// Those that are installed, with the one to use if the user has no preference coming first.
    static var folderEditors: [URL] {
        StarportCore.folderEditors().compactMap { editor in editor.ids.compactMap(installed).first }
    }

    static func fileExtension(of file: String) -> String {
        (file as NSString).pathExtension.lowercased()
    }

    // MARK: Choosing

    /// Whether opening a file is likely to be what the user wants, as opposed to having it. Archives
    /// would only be unpacked out of sight, and nothing from a server should be run by accident.
    static func opens(_ file: String) -> Bool {
        guard let type = type(of: file) else { return true }
        if type.conforms(to: .executable) { return type.conforms(to: .text) }
        let others: [UTType] = [.archive, .diskImage, .bundle, .internetLocation]
        // Settings for Terminal can contain a command to run.
        let more = ["com.apple.terminal.settings", "com.microsoft.internet-shortcut"]
        return !others.contains(where: type.conforms) && !more.contains(type.identifier)
    }

    /// `nil` if nobody ever heard of such files.
    private static func type(of file: String) -> UTType? {
        UTType(filenameExtension: fileExtension(of: file)).flatMap { $0.isDynamic ? nil : $0 }
    }

    /// The app to open files of this name with.
    ///
    /// It takes looking inside to know what a file is that Macs have never heard of, or mistake for
    /// something else: `.ts` is a kind of video as far as they are concerned.
    static func app(for file: String, isText: Bool) -> URL? {
        if let chosen = chosen(for: file) { return chosen }
        guard let type = type(of: file) else { return isText ? textEditor() : nil }
        let usual = NSWorkspace.shared.urlForApplication(toOpen: type)
        // Terminal would run them, whatever is in there.
        if !type.conforms(to: .shellScript) {
            guard isText else { return usual }
            let isMistaken = type.conforms(to: .audiovisualContent) || type.conforms(to: .x509Certificate)
            guard isMistaken || type.conforms(to: .text) else { return usual }
            // Text of a kind that there are better apps for than text editors.
            if type.conforms(to: .image) || type.conforms(to: .delimitedText),
                let usual, !browsers.contains(usual)
            {
                return usual
            }
        }
        if let preferred = preferredTextEditor { return preferred }
        if let usual, textEditors.contains(usual) { return usual }
        guard type.conforms(to: .html) else { return textEditor() }
        // TextEdit shows the page, and writes its own idea of HTML when saving.
        return bestTextEditor(besides: ["com.apple.TextEdit"]) ?? usual
    }

    private static var browsers: Set<URL> {
        URL(string: "https://example.com").map { Set(NSWorkspace.shared.urlsForApplications(toOpen: $0)) } ?? []
    }

    /// Browsers and terminals open text as well, but not to edit it.
    private static var textEditors: Set<URL> {
        Set(NSWorkspace.shared.urlsForApplications(toOpen: .plainText)).subtracting(browsers)
            .subtracting(NSWorkspace.shared.urlsForApplications(toOpen: .unixExecutable))
    }

    private static func textEditor() -> URL? { preferredTextEditor ?? bestTextEditor() }

    /// What the user opens other text with. Something that is made for code is preferred, as that is
    /// what most text on servers is.
    private static func bestTextEditor(besides excluded: Set<String> = []) -> URL? {
        let types: [UTType?] = [.plainText, UTType(filenameExtension: "css"), .javaScript, .json, .xml]
        let editors = textEditors
        let candidates = types.compactMap { $0.flatMap(NSWorkspace.shared.urlForApplication(toOpen:)) }
            .filter { editors.contains($0) }
            .map { (url: $0, id: Bundle(url: $0)?.bundleIdentifier ?? "") }
            .filter { !excluded.contains($0.id) }
        return (candidates.first { !["com.apple.TextEdit", "com.apple.dt.Xcode"].contains($0.id) }
            ?? candidates.first)?.url
    }

    /// All apps that can open such a file, by name.
    static func apps(for file: String) -> [URL] {
        let type = type(of: file)
        var apps = type.map(NSWorkspace.shared.urlsForApplications(toOpen:)) ?? []
        if type.map({ $0.conforms(to: .text) || $0.conforms(to: .audiovisualContent) }) ?? true {
            apps += NSWorkspace.shared.urlsForApplications(toOpen: .plainText)
        }
        return unique(apps)
    }

    /// By name. Several copies of an app are common on developers' Macs. The first is the preferred one.
    private static func unique(_ apps: [URL]) -> [URL] {
        var known: Set<String> = []
        return apps.filter { known.insert(Bundle(url: $0)?.bundleIdentifier ?? $0.path).inserted }
            .map { (name(of: $0), $0) }
            .sorted { $0.0.localizedStandardCompare($1.0) == .orderedAscending }
            .map(\.1)
    }

    static func name(of app: URL) -> String {
        let name = FileManager.default.displayName(atPath: app.path)
        return name.hasSuffix(".app") ? String(name.dropLast(4)) : name
    }

    // MARK: Opening

    static func open(_ file: URL, with app: URL?) async throws {
        let name = file.lastPathComponent
        var app = app
        if app == nil { app = Self.app(for: name, isText: await TextFiles.looksLikeText(file)) }
        guard let app else {
            throw CocoaError(
                .fileReadUnsupportedScheme,
                userInfo: [
                    NSLocalizedDescriptionKey:
                        String(localized: "There is no app for files of this type. You can choose one with File > Open With.")
                ])
        }
        try await NSWorkspace.shared.open([file], withApplicationAt: app, configuration: .init())
    }
}
