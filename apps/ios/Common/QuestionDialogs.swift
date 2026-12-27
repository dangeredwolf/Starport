import StarportCore
import UIKit

/// Asks on top of whatever the user is looking at.
final class QuestionDialogs: Dialogs {
    /// Finds something to ask on top of. May take until the user comes back to the app.
    var host: () async -> UIViewController? = { nil }
    /// One at a time.
    private var last: Task<Answer?, Never>?

    private func ask(_ question: Question) async -> Answer? {
        let previous = last
        let task = Task { () -> Answer? in
            _ = await previous?.value
            guard !Task.isCancelled else { return nil }
            return await host()?.ask(question)
        }
        last = task
        return await withTaskCancellationHandler {
            await task.value
        } onCancel: {
            task.cancel()
        }
    }

    // MARK: Secrets

    func secret(
        _ request: SecretRequest, about subject: Subject, on connection: Connection?
    ) async -> (secret: String, remember: Bool)? {
        guard let answer = await ask(Self.question(request, about: subject)), answer.choice != nil else {
            return nil
        }
        return (answer.text, answer.isOn)
    }

    static func question(_ request: SecretRequest, about subject: Subject) -> Question {
        let text = SecretText(request, about: subject)
        return Question(
            symbol: text.isCode ? "ellipsis.rectangle" : "key.fill", title: text.title, message: text.message,
            field: .init(prompt: text.prompt, isSecret: text.isSecret, isCode: text.isCode),
            toggle: text.isCode ? nil : String(localized: "Remember in Keychain"),
            choices: [.init(title: text.action)])
    }

    // MARK: Trust

    func trust(
        _ question: TrustQuestion, about subject: Subject, on connection: Connection?
    ) async -> (isTrusted: Bool, remember: Bool) {
        let answer = await ask(Self.question(question, about: subject))
        // The core keeps track of SSH keys that were accepted.
        let remember = if case .certificate = question { answer?.isOn ?? false } else { true }
        return (answer?.choice != nil, remember)
    }

    static func question(_ question: TrustQuestion, about subject: Subject) -> Question {
        let text = TrustText(question, about: subject)
        guard case .certificate = question else {
            return Question(
                symbol: text.isWarning ? "exclamationmark.triangle" : "questionmark.circle",
                isWarning: text.isWarning, title: text.title, message: text.message, fingerprint: text.fingerprint,
                choices: [.init(title: text.action)])
        }
        return Question(
            symbol: "exclamationmark.shield", isWarning: text.isWarning, title: text.title, message: text.message,
            fingerprint: text.fingerprint, toggle: String(localized: "Always trust this certificate"),
            toggleIsOn: false, choices: [.init(title: String(localized: "Connect Anyway"), isDestructive: true)])
    }

    // MARK: Conflicts

    func conflict(
        over item: Transfer.Item, of transfer: Transfer
    ) async -> ConflictAnswer {
        let text = ConflictText(over: item, of: transfer)
        let wayOut = text.choices.count - 1
        let question = Question(
            symbol: item.isFolder ? "folder.badge.questionmark" : "doc.on.doc", title: text.title,
            message: text.message, toggle: text.hasMore ? String(localized: "Apply to all conflicts") : nil,
            toggleIsOn: false, choices: text.choices[..<wayOut].map { .init(title: $0.title) },
            wayOut: text.choices[wayOut].title)
        guard let answer = await ask(question) else { return ConflictAnswer(resolution: .stop, forAll: false) }
        return ConflictAnswer(resolution: text.choices[answer.choice ?? wayOut].resolution, forAll: answer.isOn)
    }
}
