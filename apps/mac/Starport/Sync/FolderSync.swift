import Foundation
import StarportCore

/// A folder on a server that something can be synchronized with.
struct SyncPlace {
    let connection: Connection
    let folder: RemotePath

    /// With the whole path, as others may go by the same name.
    var title: String {
        String(localized: "“\(folder.text)” on \(connection.server.title)", comment: "A folder, and the name of its server")
    }

    static func == (one: SyncPlace, other: SyncPlace) -> Bool {
        one.connection === other.connection && one.folder == other.folder
    }
}

/// Keeps two folders the same: what to do, what that comes down to, and how it went. The first one is on a server.
final class FolderSync {
    enum Stage { case setup, comparing, review, working, done }

    enum Outcome { case success, incomplete, stopped, failure }

    /// What the user can choose between.
    static let modes: [SyncMode] = [
        .both, .update(to: .second), .update(to: .first), .mirror(to: .second), .mirror(to: .first),
    ]

    /// A step, or something that is left alone anyway.
    struct Line {
        let name: String
        let detail: String
        var isRemoval = false
        /// `nil` if there is nothing to say yes or no to.
        var isOn: Bool?
        /// Whether to choose which file to keep.
        var isConflict = false
        var kept: SyncEnd?
    }

    /// There is no use in reading more than that.
    private static let mostProblems = 100

    unowned let app: AppContext
    let place: SyncPlace
    let others: [SyncPlace]
    enum Destination {
        case mac
        // No folder while connecting or navigating. Never fall back to a remembered local folder.
        case server(SyncPlace?)
    }
    var destination = Destination.mac
    var folder: URL?
    var mode = SyncMode.both
    var keepsNewer = false
    /// Patterns with commas in between.
    var excludes = ""
    var trustsSize = false

    private(set) var stage = Stage.setup
    private(set) var title = ""
    private(set) var detail = ""
    /// How much is done, if anybody can tell.
    private(set) var fraction: Double?
    private(set) var outcome = Outcome.success
    /// What there is to review, or what went wrong.
    var lineCount: Int { stage == .review ? order.count + notes.count : problems.count }

    /// Another stage, or something else to review.
    var onChange: () -> Void = {}
    /// Only `detail` and `fraction` are different.
    var onProgress: () -> Void = {}

    private var plan: SyncPlan?
    private var steps: [SyncStep] = []
    private var notes: [SyncNote] = []
    /// The step for each line. What needs a decision comes first, and `notes` come last.
    private var order: [Int] = []
    private var problems: [Line] = []
    /// What `plan` is about, as the server may be called something else by now.
    private var names: [String] = []
    private var work: Task<Void, Never>?
    private var progress: () -> Void = {}
    private lazy var heartbeat = Heartbeat("Synchronizing folders") { [weak self] in
        self?.progress()
        self?.onProgress()
    }

    init(_ place: SyncPlace, others: [SyncPlace], app: AppContext) {
        self.place = place
        self.others = others
        self.app = app
    }

    private var storage: String { app.folder.appending(path: "Syncs.db").path }

    /// Suggests what the folder was synchronized with the last time.
    func suggestFolder() async {
        let last = try? await lastSyncedFolder(
            storage: storage, session: place.connection.session, folder: place.folder)
        guard folder == nil, stage == .setup, let last else { return }
        folder = URL(filePath: last, directoryHint: .isDirectory)
        onChange()
    }

    // MARK: Before

    var otherPlace: SyncPlace? {
        if case .server(let place) = destination { place } else { nil }
    }

    var destinationWarning: String? {
        guard let other = otherPlace else { return nil }
        if other.connection.isTopList(other.folder) { return String(localized: "Open a share or bucket to sync.") }
        if place.connection.server.isSameConnection(as: other.connection.server),
            place.folder.isInside(other.folder) || other.folder.isInside(place.folder) {
            return String(localized: "Choose separate folders. Neither can contain the other.")
        }
        return nil
    }

    var canCompare: Bool {
        switch destination {
        case .mac: folder != nil
        case .server(let other): other != nil && destinationWarning == nil
        }
    }

    /// What the sides are called, which is as much as it takes to tell them apart.
    var sideNames: [String] {
        guard let other = otherPlace else {
            let (server, here) = (
                place.connection.server, String(localized: "this Mac", comment: "As in “Copy to this Mac”")
            )
            // Somebody may have called it that.
            return [server.title == here ? server.address(of: place.folder) : server.title, here]
        }
        let ways: [(SyncPlace) -> String] = [
            { $0.connection.server.title }, { Words.quoted($0.folder.displayName) }, { Words.quoted($0.folder.text) },
            { $0.connection.server.address(of: $0.folder) },
        ]
        let names = ways.lazy.map { [$0(self.place), $0(other)] }
        return names.first { $0[0] != $0[1] } ?? [place.title, other.title]
    }

    static func name(of end: SyncEnd, in names: [String]) -> String { names[end == .first ? 0 : 1] }

    func title(of mode: SyncMode) -> String {
        switch mode {
        case .both: String(localized: "Keep Both the Same")
        case .update(let end): String(localized: "Update \(Self.name(of: end, in: sideNames))")
        case .mirror(let end): String(localized: "Mirror to \(Self.name(of: end, in: sideNames))")
        }
    }

    /// What the mode means.
    var explanation: String {
        switch mode {
        case .both:
            String(localized: """
                What you add, change, or delete on either side is done on the other as well. Nothing is deleted the \
                first time.
                """)
        case .update(let end):
            String(localized: """
                Sends new and newer files to \(Self.name(of: end, in: sideNames)). Nothing is deleted.
                """)
        case .mirror(let end):
            String(localized: """
                Makes \(Self.name(of: end, in: sideNames)) the same as the other side. Files that only exist there \
                are deleted.
                """)
        }
    }

    /// With a mirror, there is no question which one to keep.
    var canConflict: Bool { if case .mirror = mode { false } else { true } }

    // MARK: Comparing

    func compare() {
        guard stage == .setup, canCompare else { return }
        let second: SyncSide
        switch destination {
        case .mac:
            guard let folder else { return }
            second = .here(path: folder.path)
        case .server(let other):
            guard let other else { return }
            second = .there(session: other.connection.session, folder: other.folder)
        }
        let pair = SyncPair(
            storage: storage, first: .there(session: place.connection.session, folder: place.folder), second: second)
        let options = SyncOptions(
            mode: mode, conflicts: keepsNewer ? .keepNewer : .leave,
            excludes: excludes.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) },
            trustsSize: trustsSize)
        names = sideNames
        begin(.comparing, title: String(localized: "Comparing…")) { [weak self] in
            let now = pair.progress()
            guard now.isReading else {
                self?.say(Words.items(Int(clamping: now.found)))
                return
            }
            let (done, all) = (now.filesDone.formatted(), now.files.formatted())
            self?.say(
                String(localized: "Reading files that look alike: \(done) of \(all)"), now.bytesDone, of: now.bytes)
        }
        work = Task { [self] in
            do {
                let plan = try await cancellable { try await pair.compare(options: options, cancellation: $0) }
                // The user went back.
                guard !Task.isCancelled else { return }
                compared(plan)
            } catch {
                if !Task.isCancelled { finish(.failure(error)) }
            }
        }
    }

    private func compared(_ plan: SyncPlan) {
        self.plan = plan
        steps = plan.steps()
        notes = plan.notes()
        let isConflict = { (step: Int) in self.steps[step].reason == .changedOnBoth }
        order = steps.indices.filter(isConflict) + steps.indices.filter { !isConflict($0) }
        if steps.isEmpty, plan.summary().isEmpty {
            // There may still be something to remember for the next time.
            synchronize()
            return
        }
        heartbeat.isRunning = false
        stage = .review
        title = String(localized: "Review Changes")
        detail = Self.describe(plan.summary(), names: names)
        onChange()
    }

    // MARK: Reviewing

    func line(_ index: Int) -> Line {
        guard stage == .review else { return problems[index] }
        guard index < order.count else { return Self.describe(notes[index - order.count]) }
        let step = steps[order[index]]
        var detail = explain(step)
        if step.size > 0 { detail = Words.row(detail, Words.bytes(step.size)) }
        var line = Line(name: step.isFolder ? step.name + "/" : step.name, detail: detail)
        if case .remove = step.action { line.isRemoval = true }
        if step.reason == .changedOnBoth {
            line.isConflict = true
            // What is not replaced is kept.
            if case .copy(let end) = step.action { line.kept = (end == .first) == step.isOn ? .second : .first }
        } else {
            line.isOn = step.isOn
        }
        return line
    }

    func set(_ line: Int, isOn: Bool) {
        guard stage == .review, order.indices.contains(line) else { return }
        plan?.setOn(step: UInt32(order[line]), isOn: isOn)
        reviewed()
    }

    /// Without `end`, both files stay as they are.
    func keep(_ end: SyncEnd?, at line: Int) {
        guard stage == .review, order.indices.contains(line) else { return }
        plan?.resolve(step: UInt32(order[line]), keep: end)
        reviewed()
    }

    private func reviewed() {
        guard let plan else { return }
        // Others may have followed.
        steps = plan.steps()
        detail = Self.describe(plan.summary(), names: names)
        onChange()
    }

    /// The choices for a conflict, beginning with neither.
    var keepTitles: [String] {
        [String(localized: "Decide Later")] + names.map { String(localized: "Keep the One on \($0)") }
    }

    /// The side that is about to lose most of its files. To be asked about, as more often than not somebody has
    /// picked the wrong folder.
    var drasticSide: String? { plan?.summary().drastic.map { Self.name(of: $0, in: names) } }

    private func explain(_ step: SyncStep) -> String {
        if step.reason == .changedOnBoth, !step.isOn { return String(localized: "Changed on both sides") }
        let name = { Self.name(of: $0, in: self.names) }
        let what: String
        switch step.action {
        case .makeFolder(let end): what = String(localized: "New folder on \(name(end))")
        case .copy(let end):
            let isThere = (end == .first ? step.first : step.second) != nil
            what = isThere ? String(localized: "Replace on \(name(end))") : String(localized: "Copy to \(name(end))")
        case .remove(let end): what = String(localized: "Delete from \(name(end))")
        case .conflict: return String(localized: "Changed on both sides")
        }
        return switch step.reason {
        case .replacesNewer: Words.row(what, String(localized: "the one there is newer or was changed"))
        case .changedAndDeleted: Words.row(what, String(localized: "was deleted there, but has changed since"))
        default: what
        }
    }

    private static func describe(_ note: SyncNote) -> Line {
        let why = switch note.obstacle {
        case .unreadable(let message): message
        case .link: String(localized: "it is a link")
        case .notAFile: String(localized: "it is neither a file nor a folder")
        case .sameName: String(localized: "there are several by that name")
        case .unseen: String(localized: "it seems to lead back to a folder that it is in")
        case .otherKind: String(localized: "it is a file on one side and a folder on the other")
        case .impossibleName: String(localized: "such a name is not possible on this Mac")
        case .own: String(localized: "Starport keeps track of both sides in it")
        }
        return Line(name: note.name, detail: String(localized: "Left alone: \(why)"))
    }

    static func describe(_ summary: SyncSummary, names: [String]) -> String {
        var said: [String] = []
        for (changes, place) in zip([summary.first, summary.second], names) {
            if changes.files > 0 {
                let size = Words.bytes(changes.bytes)
                said.append(String(localized: "\(Int(clamping: changes.files)) files to \(place) (\(size))"))
            }
            if changes.folders > 0 {
                said.append(String(localized: "\(Int(clamping: changes.folders)) new folders on \(place)"))
            }
            if changes.removals > 0 {
                said.append(String(localized: "\(Int(clamping: changes.removals)) items will be deleted from \(place)"))
            }
        }
        if summary.conflicts > 0 {
            said.append(String(localized: """
                \(Int(clamping: summary.conflicts)) files were changed on both sides and need a decision
                """))
        }
        return said.isEmpty ? String(localized: "There is nothing to do.") : said.joined(separator: "\n")
    }

    // MARK: Synchronizing

    func synchronize() {
        guard stage == .review || stage == .comparing, let plan else { return }
        var touched = plan.touched(on: .first).map { (place.connection, $0) }
        if let other = otherPlace { touched += plan.touched(on: .second).map { (other.connection, $0) } }
        begin(.working, title: String(localized: "Synchronizing…")) { [weak self] in
            let now = plan.progress()
            let (done, all) = (now.filesDone.formatted(), now.files.formatted())
            let files = String(localized: "\(done) of \(all) files")
            if now.bytes > 0 {
                self?.say(Words.row(files, Words.bytes(now.bytesDone, of: now.bytes)), now.bytesDone, of: now.bytes)
            } else {
                self?.say(files, now.filesDone, of: now.files)
            }
        }
        app.syncs.append(self)
        work = Task { [self, app] in
            let result: Result<SyncReport, any Error>
            do {
                result = .success(try await cancellable { try await plan.apply(cancellation: $0) })
            } catch {
                result = .failure(error)
            }
            app.syncs.removeAll { $0 === self }
            // Even if that was cut short.
            for (connection, folder) in touched { connection.changed(folder) }
            finish(result)
        }
    }

    private func finish(_ result: Result<SyncReport, any Error>) {
        heartbeat.isRunning = false
        problems = []
        switch result {
        case .success(let report):
            let failed = report.problems.map { Line(name: $0.path, detail: $0.message) }
            problems = Array(failed.prefix(Self.mostProblems)) + notes.prefix(Self.mostProblems).map(Self.describe)
            detail = Self.describe(report)
            if !failed.isEmpty {
                outcome = .incomplete
                title = String(localized: "\(failed.count) Items Were Left Out")
            } else if let plan, plan.summary().conflicts > 0 {
                outcome = .success
                title = String(localized: "Synchronized, Except for Conflicts")
            } else {
                outcome = .success
                title = detail.isEmpty
                    ? String(localized: "Nothing Had to Be Done") : String(localized: "Synchronized")
            }
        case .failure(let error) where error.isCancellation:
            outcome = .stopped
            title = String(localized: "Stopped")
            detail = String(localized: "What was done until now stays. Synchronize again to go on with the rest.")
        case .failure(let error):
            outcome = .failure
            title = String(localized: "Couldn't Synchronize")
            detail = Words.sentence(error.localizedDescription)
        }
        // The report can stay in Transfers long after a large comparison.
        progress = {}
        plan = nil
        steps = []
        order = []
        notes = []
        stage = .done
        onChange()
    }

    private static func describe(_ report: SyncReport) -> String {
        var said: [String] = []
        if report.copied > 0 { said.append(String(localized: "\(Int(clamping: report.copied)) files copied")) }
        if report.created > 0 { said.append(String(localized: "\(Int(clamping: report.created)) folders created")) }
        if report.removed > 0 { said.append(String(localized: "\(Int(clamping: report.removed)) items deleted")) }
        return said.joined(separator: " – ")
    }

    // MARK: All along

    private func begin(_ stage: Stage, title: String, progress: @escaping () -> Void) {
        self.stage = stage
        self.title = title
        self.progress = progress
        progress()
        heartbeat.isRunning = true
        onChange()
    }

    private func say(_ text: String, _ done: UInt64 = 0, of all: UInt64 = 0) {
        detail = text
        fraction = all > 0 ? Double(done) / Double(all) : nil
    }

    /// To choose something else.
    func goBack() {
        guard stage == .comparing || stage == .review else { return }
        work?.cancel()
        heartbeat.isRunning = false
        plan = nil
        stage = .setup
        onChange()
    }

    /// Whatever was done until then is remembered, and comparing again finds the rest.
    func stop() {
        work?.cancel()
        // Nothing comes of a comparison then, while synchronizing still has a result.
        if stage == .comparing { heartbeat.isRunning = false }
    }

    /// Waits for what `stop` leads to.
    func ended() async { await work?.value }
}
