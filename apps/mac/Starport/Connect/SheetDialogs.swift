import AppKit
import StarportCore

/// Asks in the window that a question is about.
final class SheetDialogs: Dialogs {
    // MARK: Presence

    /// The dialog for this comes from the system, and belongs to no window.
    func confirmPresence(for purpose: PresencePurpose) async -> Presence { await PresenceCheck.run(for: purpose) }

    // MARK: Secrets

    func secret(
        _ request: SecretRequest, about subject: Subject, on connection: Connection?
    ) async -> (secret: String, remember: Bool)? {
        let question = SecretAlert(request, about: subject)
        guard await present(question.alert, for: connection) == .alertFirstButtonReturn else { return nil }
        return (question.field.stringValue, question.remember?.state == .on)
    }

    // MARK: Trust

    func trust(
        _ question: TrustQuestion, about subject: Subject, on connection: Connection?
    ) async -> (isTrusted: Bool, remember: Bool) {
        let text = TrustText(question, about: subject)
        let alert = NSAlert()
        if text.isWarning { alert.alertStyle = .critical }
        alert.messageText = text.title
        alert.informativeText = text.message
        alert.accessoryView = fingerprintView(text.fingerprint.title, text.fingerprint.value)
        switch question {
        case .unknownHost where !text.isWarning:
            alert.addButton(withTitle: text.action)
            alert.addButton(withTitle: String(localized: "Cancel"))
            return (await present(alert, for: connection) == .alertFirstButtonReturn, true)
        case .unknownHost, .command:
            // It takes more than the Return key to run something.
            alert.addButton(withTitle: String(localized: "Cancel"))
            alert.addButton(withTitle: text.action).hasDestructiveAction = true
            return (await present(alert, for: connection) == .alertSecondButtonReturn, true)
        case .certificate: break
        }
        alert.showsSuppressionButton = true
        alert.suppressionButton?.title = String(localized: "Always trust this certificate")
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.addButton(withTitle: String(localized: "Connect Anyway")).hasDestructiveAction = true
        let isTrusted = await present(alert, for: connection) == .alertSecondButtonReturn
        return (isTrusted, alert.suppressionButton?.state == .on)
    }

    /// In a field of its own because it is meant to be compared character by character. As part of
    /// the text it would be hyphenated where the line ends.
    private func fingerprintView(_ title: String, _ fingerprint: String) -> NSView {
        let label = NSTextField(labelWithString: title)
        label.textColor = .secondaryLabelColor
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        let value = NSTextField(wrappingLabelWithString: fingerprint)
        value.font = .monospacedSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
        value.lineBreakMode = .byCharWrapping
        value.preferredMaxLayoutWidth = 360
        let stack = NSStackView(views: [label, value])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 2
        stack.frame.size = stack.fittingSize
        return stack
    }

    // MARK: Conflicts

    func conflict(
        over item: Transfer.Item, of transfer: Transfer
    ) async -> ConflictAnswer {
        let text = ConflictText(over: item, of: transfer)
        let alert = NSAlert()
        alert.messageText = text.title
        alert.informativeText = text.message
        for choice in text.choices { alert.addButton(withTitle: choice.title) }
        alert.buttons.last?.keyEquivalent = "\u{1b}"
        if text.hasMore {
            alert.showsSuppressionButton = true
            alert.suppressionButton?.title = String(localized: "Apply to all conflicts")
        }
        let response = await present(alert, for: transfer.connection)
        let index = response.rawValue - NSApplication.ModalResponse.alertFirstButtonReturn.rawValue
        // Anything else means that the question went away.
        let resolution = text.choices.indices.contains(index) ? text.choices[index].resolution : .stop
        return ConflictAnswer(resolution: resolution, forAll: alert.suppressionButton?.state == .on)
    }

    // MARK: Sheets

    /// If the reason for asking goes away, so does the question.
    private func present(_ alert: NSAlert, for connection: Connection?) async -> NSApplication.ModalResponse {
        guard !Task.isCancelled, let window = BrowserWindowController.window(for: connection) else {
            return .cancel
        }
        // A saved server can ask for credentials while the synchronization sheet is open.
        let parent = window.attachedSheet.flatMap { $0.contentViewController is SyncSheetController ? $0 : nil } ?? window
        let sheet = alert.window
        return await withTaskCancellationHandler {
            await alert.beginSheetModal(for: parent)
        } onCancel: {
            Task { @MainActor in
                sheet.sheetParent?.endSheet(sheet, returnCode: .cancel)
            }
        }
    }
}

final class SecretAlert {
    let alert = NSAlert()
    let field: NSTextField
    private(set) var remember: NSButton?

    init(_ request: SecretRequest, about subject: Subject) {
        let text = SecretText(request, about: subject)
        alert.messageText = text.title
        alert.informativeText = text.message
        field = text.isSecret ? NSSecureTextField() : NSTextField()
        field.placeholderString = text.prompt
        alert.addButton(withTitle: text.action)
        alert.addButton(withTitle: String(localized: "Cancel"))

        field.translatesAutoresizingMaskIntoConstraints = false
        field.setAccessibilityLabel(text.prompt)
        let stack = NSStackView(views: [field])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 10
        if !text.isCode {
            let button = NSButton(
                checkboxWithTitle: String(localized: "Remember in Keychain"), target: nil, action: nil)
            button.state = .on
            stack.addArrangedSubview(button)
            remember = button
        }
        field.widthAnchor.constraint(equalToConstant: 260).isActive = true
        stack.frame.size = stack.fittingSize
        alert.accessoryView = stack
        alert.window.initialFirstResponder = field
    }
}

/// A saved password can fill the field, but the sheet is always required.
enum SudoSheet {
    /// `task` is what the user has no permission for, such as “Deleting this”.
    static func ask(_ connection: Connection, in window: NSWindow, for task: String?) async throws -> Connection {
        let prompt = try await connection.prepareSudo()
        guard !Task.isCancelled, !connection.isClosed, window.isVisible else { throw CancellationError() }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = String(localized: "Enter Sudo Mode?")
        let isPasswordless = prompt.isPasswordless()
        var parts = [String(localized: "You can temporarily enable sudo operations in this tab.")]
        if let task { parts.insert(String(localized: "\(task) requires elevated permissions."), at: 0) }
        parts.append(
            isPasswordless
                ? String(localized: "\(prompt.account()) has passwordless sudo enabled.")
                : String(localized: "Enter the password of \(prompt.account())."))
        alert.informativeText = parts.joined(separator: "\n\n")
        // Sudo asks for the password of whoever is logged in. That cannot be somebody else.
        let user = NSTextField(string: prompt.user())
        user.isEnabled = false
        user.setAccessibilityLabel(String(localized: "User"))
        let password = NSSecureTextField()
        password.placeholderString = String(localized: "Sudo password")
        password.setAccessibilityLabel(String(localized: "Sudo password"))
        password.stringValue = prompt.password() ?? ""
        let remember = NSButton(
            checkboxWithTitle: String(localized: "Remember sudo password in Keychain"), target: nil, action: nil)
        if !isPasswordless {
            let stack = NSStackView(
                views: [NSTextField(labelWithString: String(localized: "User")), user, password, remember])
            stack.orientation = .vertical
            stack.alignment = .leading
            stack.spacing = 8
            for field in [user, password] { field.widthAnchor.constraint(equalToConstant: 300).isActive = true }
            stack.frame.size = stack.fittingSize
            alert.accessoryView = stack
            alert.window.initialFirstResponder = password
        }
        alert.addButton(withTitle: String(localized: "Enter Sudo Mode"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        guard await alert.beginSheetModal(for: window) == .alertFirstButtonReturn, !Task.isCancelled else {
            throw CancellationError()
        }
        return try await connection.elevated(
            prompt, password: password.stringValue, remember: remember.state == .on)
    }

    /// Whether to go back to ordinary permissions, which is what the button for it suggests.
    static func confirmExit(from elevated: Connection, transfers: TransferCenter, in window: NSWindow) async -> Bool {
        let alert = NSAlert()
        alert.messageText = String(localized: "Exit Sudo Mode?")
        var parts = [
            String(localized: "File operations in this tab have root permissions.")
        ]
        if transfers.active.contains(where: { $0.connection === elevated }) {
            parts.append(String(localized: "Transfers that were started in sudo mode will be stopped."))
        }
        alert.informativeText = parts.joined(separator: "\n\n")
        alert.addButton(withTitle: String(localized: "Exit Sudo Mode"))
        alert.addButton(withTitle: String(localized: "Stay in Sudo Mode")).keyEquivalent = "\u{1b}"
        return await alert.beginSheetModal(for: window) == .alertFirstButtonReturn
    }
}
