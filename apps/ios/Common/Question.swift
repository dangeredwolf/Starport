import SwiftUI
import UIKit

/// Something to ask the user, with more to it than an alert has room for.
struct Question {
    struct Field {
        let prompt: String
        var isSecret = true
        var isCode = false
    }

    struct Choice {
        let title: String
        var isDestructive = false
    }

    var symbol: String
    var isWarning = false
    var title: String
    var message = ""
    /// In a field of its own because it is meant to be compared character by character.
    var fingerprint: (title: String, value: String)?
    var field: Field?
    /// Something to agree to on the side.
    var toggle: String?
    var toggleIsOn = true
    /// The first is what most people want. There is always a way out as well.
    var choices: [Choice]
    var wayOut = String(localized: "Cancel")
}

struct Answer {
    /// Which of the choices. `nil` for the way out.
    let choice: Int?
    let text: String
    let isOn: Bool
}

struct QuestionView: View {
    let question: Question
    let onAnswer: (Answer) -> Void
    @State private var text = ""
    @State private var isOn: Bool
    @FocusState private var isTyping: Bool

    init(_ question: Question, onAnswer: @escaping (Answer) -> Void) {
        self.question = question
        self.onAnswer = onAnswer
        _isOn = State(initialValue: question.toggleIsOn)
    }

    private func answer(_ choice: Int?) {
        onAnswer(Answer(choice: choice, text: text, isOn: question.toggle != nil && isOn))
    }

    var body: some View {
        VStack(spacing: 20) {
            Image(systemName: question.symbol)
                .font(.system(size: 40))
                .foregroundStyle(question.isWarning ? AnyShapeStyle(.orange) : AnyShapeStyle(.tint))
                .accessibilityHidden(true)
            VStack(spacing: 8) {
                Text(question.title)
                    .font(.title3.bold())
                    .multilineTextAlignment(.center)
                    .accessibilityAddTraits(.isHeader)
                if !question.message.isEmpty {
                    Text(question.message)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(question.message.contains("\n•") ? .leading : .center)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
            if let (title, value) = question.fingerprint { fingerprint(title, value) }
            if let field = question.field { entry(field) }
            if let toggle = question.toggle {
                Toggle(toggle, isOn: $isOn).font(.subheadline)
            }
            VStack(spacing: 10) {
                ForEach(question.choices.indices, id: \.self) { index in
                    let choice = question.choices[index]
                    button(choice.title, isMain: index == 0 && !question.isWarning, isDestructive: choice.isDestructive) {
                        answer(index)
                    }
                    .keyboardShortcut(index == 0 && !question.isWarning ? .defaultAction : nil)
                }
                button(question.wayOut, isMain: question.isWarning) { answer(nil) }
                    .keyboardShortcut(.cancelAction)
            }
        }
        .padding(24)
        .onAppear { isTyping = question.field != nil }
    }

    @ViewBuilder
    private func button(
        _ title: String, isMain: Bool = false, isDestructive: Bool = false, action: @escaping () -> Void
    ) -> some View {
        let button = Button(role: isDestructive ? .destructive : nil, action: action) {
            Text(title).frame(maxWidth: .infinity).fontWeight(isMain ? .semibold : .regular)
        }
        .controlSize(.large)
        .buttonBorderShape(.capsule)
        if isMain { button.buttonStyle(.borderedProminent) } else { button.buttonStyle(.bordered) }
    }

    private func fingerprint(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.footnote.monospaced()).textSelection(.enabled)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 12))
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private func entry(_ field: Question.Field) -> some View {
        Group {
            if field.isSecret {
                SecureField(field.prompt, text: $text)
                    .textContentType(field.isCode ? .oneTimeCode : .password)
            } else {
                TextField(field.prompt, text: $text)
                    .textContentType(field.isCode ? .oneTimeCode : nil)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            }
        }
        .focused($isTyping)
        .submitLabel(.go)
        .onSubmit { answer(0) }
        .padding(12)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 12))
    }
}

/// A sheet that is as tall as what is in it.
class FittedSheet<Content: View>: UIHostingController<ScrollView<Content>> {
    private let measure: UIHostingController<Content>
    /// How wide this really is, once it is known. Sheets are not always as wide as asked.
    private var width: CGFloat = 420

    init(_ content: Content) {
        measure = UIHostingController(rootView: content)
        super.init(rootView: ScrollView { content })
        isModalInPresentation = true
        modalPresentationStyle = .formSheet
        preferredContentSize = CGSize(width: width, height: height)
        sheetPresentationController?.detents = [
            .custom { [weak self] in min(self?.height ?? 0, $0.maximumDetentValue) }
        ]
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private var height: CGFloat {
        measure.sizeThatFits(in: CGSize(width: width, height: .greatestFiniteMagnitude)).height
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        // Only when there is more than fits.
        contentScrollView(for: .top)?.alwaysBounceVertical = false
        registerForTraitChanges([UITraitPreferredContentSizeCategory.self]) { (self: Self, _) in self.fit() }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        guard view.bounds.width > 0, view.bounds.width != width else { return }
        width = view.bounds.width
        fit()
    }

    private func fit() {
        preferredContentSize.height = height
        sheetPresentationController?.invalidateDetents()
    }
}

final class QuestionViewController: FittedSheet<QuestionView> {
    let question: Question
    private var onAnswer: ((Answer?) -> Void)?
    private var pendingAnswer: Answer?
    private var isFinishing = false
    private var isDismissingSelf = false

    /// Called once, after dismissal finishes, or without an answer if the question went away by itself.
    init(_ question: Question, onAnswer: @escaping (Answer?) -> Void) {
        self.question = question
        self.onAnswer = onAnswer
        var answered: (Answer) -> Void = { _ in }
        super.init(QuestionView(question) { answered($0) })
        answered = { [weak self] in self?.finish($0) }
    }

    private func complete() {
        guard let onAnswer else { return }
        self.onAnswer = nil
        onAnswer(pendingAnswer)
    }

    /// `nil` takes the question back.
    func finish(_ answer: Answer?) {
        guard onAnswer != nil else { return }
        if !isFinishing {
            isFinishing = true
            pendingAnswer = answer
        }
        guard !isDismissingSelf else { return }
        isDismissingSelf = true
        Task {
            await ModalCoordinator.dismiss(self)
            complete()
        }
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        // Together with whatever it was on top of, or after an external dismissal.
        guard !isDismissingSelf, onAnswer != nil else { return }
        if isBeingDismissed || presentingViewController == nil {
            if !isFinishing {
                isFinishing = true
                pendingAnswer = nil
            }
            if let coordinator = transitionCoordinator {
                isDismissingSelf = true
                Task { @MainActor in
                    await ModalCoordinator.waitFor(coordinator)
                    self.complete()
                }
            } else {
                complete()
            }
        }
    }
}

extension UIViewController {
    /// Asks on top of this. There is no answer if whoever asks is cancelled, or this goes away.
    func ask(_ question: Question) async -> Answer? {
        guard !Task.isCancelled else { return nil }
        await ModalCoordinator.beginQuestion()
        defer { ModalCoordinator.endQuestion() }
        guard !Task.isCancelled, viewIfLoaded?.window != nil else { return nil }
        let presenter = topmost
        await ModalCoordinator.settle(presenter)
        guard !Task.isCancelled, presenter.viewIfLoaded?.window != nil,
            presenter.presentedViewController == nil
        else { return nil }
        let open = OpenQuestion()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                if open.isCancelled || Task.isCancelled {
                    return continuation.resume(returning: nil)
                }
                let controller = QuestionViewController(question) { continuation.resume(returning: $0) }
                open.controller = controller
                presenter.present(controller, animated: true)
                if controller.presentingViewController == nil {
                    controller.finish(nil)
                }
            }
        } onCancel: {
            Task { @MainActor in
                open.isCancelled = true
                open.controller?.finish(nil)
            }
        }
    }
}

private final class OpenQuestion {
    weak var controller: QuestionViewController?
    var isCancelled = false
}

/// Coordinates questions and delayed progress sheets so prompts stay reachable and never collide
/// with in-flight animated transitions.
enum ModalCoordinator {
    private static var activeQuestions = 0
    private static var waiting: [ObjectIdentifier: WaitingSession] = [:]
    private static var questionWaiters: [UUID: CheckedContinuation<Void, Never>] = [:]

    static var hasActiveQuestion: Bool { activeQuestions > 0 }

    static func register(_ session: WaitingSession) {
        waiting[ObjectIdentifier(session)] = session
    }

    static func unregister(_ session: WaitingSession) {
        waiting[ObjectIdentifier(session)] = nil
    }

    static func waitUntilNoQuestion() async {
        guard activeQuestions > 0, !Task.isCancelled else { return }
        let id = UUID()
        await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                if activeQuestions == 0 || Task.isCancelled {
                    continuation.resume()
                } else {
                    questionWaiters[id] = continuation
                }
            }
        } onCancel: {
            Task { @MainActor in
                questionWaiters.removeValue(forKey: id)?.resume()
            }
        }
    }

    static func beginQuestion() async {
        activeQuestions += 1
        let sessions = Array(waiting.values)
        for session in sessions {
            await session.hideForQuestion()
        }
    }

    static func endQuestion() {
        activeQuestions = max(0, activeQuestions - 1)
        guard activeQuestions == 0 else { return }
        let waiters = Array(questionWaiters.values)
        questionWaiters = [:]
        waiters.forEach { $0.resume() }
    }

    static func settle(_ controller: UIViewController) async {
        for _ in 0..<25 {
            if let presented = controller.presentedViewController, presented.isBeingDismissed {
                if let coordinator = presented.transitionCoordinator {
                    await waitFor(coordinator)
                } else {
                    try? await Task.sleep(for: .milliseconds(20))
                }
                continue
            }
            if let coordinator = controller.transitionCoordinator {
                await waitFor(coordinator)
                continue
            }
            return
        }
    }

    static func waitFor(_ coordinator: any UIViewControllerTransitionCoordinator) async {
        await withCheckedContinuation { continuation in
            var resumed = false
            let finish = {
                guard !resumed else { return }
                resumed = true
                continuation.resume()
            }
            if !coordinator.animate(alongsideTransition: nil, completion: { _ in finish() }) {
                DispatchQueue.main.async { finish() }
            }
        }
    }

    static func dismiss(_ controller: UIViewController) async {
        if controller.isBeingPresented, let coordinator = controller.transitionCoordinator {
            await waitFor(coordinator)
        }
        if controller.presentingViewController != nil, !controller.isBeingDismissed {
            await withCheckedContinuation { continuation in
                controller.dismiss(animated: true) { continuation.resume() }
            }
        } else if controller.isBeingDismissed, let coordinator = controller.transitionCoordinator {
            await waitFor(coordinator)
        }
    }
}
