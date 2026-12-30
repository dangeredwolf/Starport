import AppKit
import StarportCore

struct EditStatus {
    let title: String
    let detail: String

    init(_ edit: Edit) {
        let name = edit.name
        switch edit.state {
        case .opening(let job):
            title = String(localized: "Opening “\(name)”")
            detail = job?.totals().progress.text ?? String(localized: "Waiting…")
        case .settled, .checking:
            title = String(localized: "Saved “\(name)”")
            let folder = edit.path.parent().displayName
            detail = edit.uploaded.map {
                let time = $0.formatted(date: .omitted, time: .shortened)
                return String(
                    localized: "To “\(folder)” on “\(edit.copy.server.title)” at \(time)",
                    comment: "Where a file was saved: a folder, a server, and the time")
            } ?? ""
        case .uploading where edit.failures > 0:
            title = String(localized: "“\(name)” is not on the server yet")
            detail = String(localized: "Trying again…")
        case .uploading(let job):
            title = String(localized: "Saving “\(name)”")
            detail = job.totals().progress.text
        case .waiting(let reason):
            title = String(localized: "“\(name)” is not on the server yet")
            detail = reason
        case .conflict(let theirs):
            title = theirs == nil
                ? String(localized: "“\(name)” was deleted on the server")
                : String(localized: "“\(name)” was changed on the server")
            detail = String(localized: "Your changes haven’t uploaded.")
        case .refused(let error):
            title = String(localized: "“\(name)” couldn't be saved to the server")
            detail = Words.sentence(withoutPath(message: error.localizedDescription, name: name))
        }
    }
}

extension Edit {
    private enum Choice { case replace, keepBoth, discard, tryAgain, sudo, export, later }

    /// Lets the user decide what is to become of changes that did not make it to the server.
    func ask() {
        guard needsDecision, question == nil,
            let window = center?.window(for: self)
        else { return }
        let alert = NSAlert()
        alert.messageText = EditStatus(self).title
        let choices: [Choice]
        switch state {
        case .conflict(theirs: .some):
            alert.informativeText = String(localized: """
                “Keep Both” saves your copy under a new name. “Use Theirs” moves your copy to the Trash.
                """)
            alert.addButton(withTitle: String(localized: "Keep Both"))
            alert.addButton(withTitle: String(localized: "Replace Theirs")).hasDestructiveAction = true
            alert.addButton(withTitle: String(localized: "Use Theirs")).hasDestructiveAction = true
            choices = [.keepBoth, .replace, .discard]
        case .conflict(theirs: nil):
            alert.informativeText = String(localized: """
                “Save Again” restores the file on the server. “Discard Mine” moves your copy to the Trash.
                """)
            alert.addButton(withTitle: String(localized: "Save Again"))
            alert.addButton(withTitle: String(localized: "Discard Mine")).hasDestructiveAction = true
            choices = [.replace, .discard]
        default:
            alert.informativeText = [
                EditStatus(self).detail, String(localized: "Your version stays on this Mac until it can be saved."),
            ].joined(separator: "\n\n")
            alert.addButton(withTitle: String(localized: "Try Again"))
            let canRetry: Bool
            if case .refused(let error as StarportError) = state {
                canRetry = error.kind == .permissionDenied && copy.server.kind == .sftp && sudoConnection == nil
            } else {
                canRetry = false
            }
            if canRetry { alert.addButton(withTitle: String(localized: "Enter Sudo Mode")) }
            alert.addButton(withTitle: String(localized: "Save a Copy…"))
            alert.addButton(withTitle: String(localized: "Discard Mine")).hasDestructiveAction = true
            choices = canRetry ? [.tryAgain, .sudo, .export, .discard] : [.tryAgain, .export, .discard]
        }
        alert.addButton(withTitle: String(localized: "Decide Later")).keyEquivalent = "\u{1b}"

        question = alert.window
        questionParent = window
        alert.beginSheetModal(for: window) { [weak self] response in
            guard let self else { return }
            question = nil
            let index = response.rawValue - NSApplication.ModalResponse.alertFirstButtonReturn.rawValue
            act(on: choices.indices.contains(index) ? choices[index] : .later, in: window)
        }
    }

    func dismissQuestion() {
        guard let question else { return }
        questionParent?.endSheet(question, returnCode: .cancel)
    }

    private func act(on choice: Choice, in window: NSWindow) {
        switch choice {
        case .replace: replaceTheirs()
        case .keepBoth: keepBoth()
        case .tryAgain: tryAgain()
        case .sudo: enterSudo(in: window)
        case .export: export(from: window)
        case .discard:
            guard case .conflict(theirs: .some) = state else {
                center?.remove(self, discardingChanges: true, in: window)
                return
            }
            attempt(in: window, failure: String(localized: "Couldn't get their version of “\(name)”")) { [self] in
                try await useTheirs()
            }
        case .later: break
        }
    }

    private func export(from window: NSWindow) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = file.lastPathComponent
        panel.beginSheetModal(for: window) { [file] response in
            guard response == .OK, let target = panel.url else { return }
            do {
                // The panel has asked whether to replace what is there. If this fails, it stays.
                try Data(contentsOf: file, options: .mappedIfSafe).write(to: target, options: .atomic)
            } catch {
                NSAlert(error: error).beginSheetModal(for: window)
            }
        }
    }
}
