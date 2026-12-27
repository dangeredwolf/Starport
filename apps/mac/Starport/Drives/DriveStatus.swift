import AppKit
import StarportCore

struct DriveStatus {
    enum Subject {
        case failure(any Error)
        /// All that will still happen by itself.
        case uploads
        case stuck(DriveFile)
        case keptBoth(RemotePath, RemotePath)
        /// The user has disconnected before everything was uploaded.
        case leftBehind
    }

    let drive: ServerDrive
    let subject: Subject
    let title: String
    let detail: String

    init(_ drive: ServerDrive, _ subject: Subject) {
        self.drive = drive
        self.subject = subject
        let server = drive.connection.server.title
        let report = drive.report
        func names(_ files: [DriveFile]) -> String { Words.nameOrCount(files.map(\.path.displayName)) }
        func notThereYet(_ files: [DriveFile]) -> String {
            files.count == 1
                ? String(localized: "“\(files[0].path.displayName)” is not on “\(server)” yet")
                : String(localized: "\(files.count) items are not on “\(server)” yet")
        }
        switch subject {
        case .failure(let error):
            title = String(localized: "“\(server)” couldn't be shown in Finder")
            detail = Words.sentence(error.localizedDescription)
        case .uploads:
            let files = report.files.filter { !$0.isStuck }
            let problem = files.contains(where: \.isUploading) ? nil : files.lazy.compactMap(\.problem).first
            if let problem {
                title = notThereYet(files)
                detail = Words.sentence(problem)
            } else {
                title = String(localized: "Uploading \(names(files)) to “\(server)”")
                detail = report.bytes == 0
                    ? String(localized: "Waiting…") : Words.bytes(report.bytesDone, of: report.bytes)
            }
        case .stuck(let file):
            title = String(localized: "“\(file.path.displayName)” couldn't be saved to the server")
            detail = Words.sentence(withoutPath(message: file.problem ?? "", name: file.path.displayName))
        case .keptBoth(let file, let copy):
            title = String(localized: "“\(file.displayName)” was changed on the server as well")
            detail = String(localized: "Yours is next to it as “\(copy.displayName)”.")
        case .leftBehind:
            title = notThereYet(report.files)
            detail = String(localized: "Uploads resume when you next connect.")
        }
    }

    static func all(_ drive: ServerDrive) -> [DriveStatus] {
        if case .disconnected = drive.state {
            return drive.report.files.isEmpty ? [] : [DriveStatus(drive, .leftBehind)]
        }
        var subjects = drive.stuck.map(Subject.stuck)
        if case .failed(let error) = drive.state { subjects.append(.failure(error)) }
        if drive.isUploading { subjects.append(.uploads) }
        subjects += drive.keptBoth.map(Subject.keptBoth)
        return subjects.map { DriveStatus(drive, $0) }
    }

    /// While something is going on.
    var totals: Totals? {
        guard case .uploads = subject else { return nil }
        let report = drive.report
        return Totals(
            files: UInt64(report.files.count { !$0.isStuck }), filesDone: 0, bytes: report.bytes,
            bytesDone: report.bytesDone, counted: true)
    }

    var isProblem: Bool {
        switch subject {
        case .failure, .stuck: true
        case .uploads, .keptBoth, .leftBehind: false
        }
    }

    /// Whether the user can make it go away.
    var isFinished: Bool {
        switch subject {
        case .keptBoth, .leftBehind: true
        case .failure, .stuck, .uploads: false
        }
    }

    /// Lets the user decide what is to become of a file that the server does not want.
    func ask() {
        guard case .stuck(let file) = subject, let window = BrowserWindowController.window(for: drive.connection),
            window.attachedSheet == nil
        else { return }
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = [detail, String(localized: "Your version stays on this Mac until it can be saved.")]
            .joined(separator: "\n\n")
        alert.addButton(withTitle: String(localized: "Try Again"))
        alert.addButton(withTitle: String(localized: "Save a Copy…"))
        alert.addButton(withTitle: String(localized: "Discard Mine")).hasDestructiveAction = true
        alert.addButton(withTitle: String(localized: "Decide Later")).keyEquivalent = "\u{1b}"
        alert.beginSheetModal(for: window) { [drive] response in
            switch response {
            case .alertFirstButtonReturn: drive.tryAgain(evenStuck: true)
            case .alertSecondButtonReturn: save(file, from: window)
            case .alertThirdButtonReturn: attempt(in: window) { try await drive.discard(file) }
            default: break
            }
        }
    }

    private func save(_ file: DriveFile, from window: NSWindow) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = localName(name: file.path.name() ?? Data())
        panel.beginSheetModal(for: window) { [drive] response in
            guard response == .OK, let target = panel.url else { return }
            attempt(in: window) { try await drive.save(file, to: target) }
        }
    }
}
