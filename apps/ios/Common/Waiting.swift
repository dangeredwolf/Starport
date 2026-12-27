import StarportCore
import SwiftUI
import UIKit

private struct WaitingView: View {
    let title: String
    let totals: () -> Totals?
    let onCancel: () -> Void

    var body: some View {
        VStack(spacing: 16) {
            Text(title).font(.headline).multilineTextAlignment(.center)
            TimelineView(.periodic(from: .now, by: 0.2)) { _ in
                let totals = totals()
                VStack(spacing: 8) {
                    if let fraction = totals?.progress.fraction {
                        ProgressView(value: min(max(fraction, 0), 1))
                    } else {
                        ProgressView(value: 0)
                    }
                    Text(totals?.progress.text ?? String(localized: "Preparing…"))
                        .font(.subheadline.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            Button(role: .cancel, action: onCancel) { Text("Cancel").frame(maxWidth: .infinity) }
                .buttonStyle(.bordered)
                .buttonBorderShape(.capsule)
                .controlSize(.large)
                .keyboardShortcut(.cancelAction)
        }
        .padding(24)
    }
}

/// Coordinates a delayed progress sheet with any active questions so prompts stay reachable.
final class WaitingSession {
    private weak var host: UIViewController?
    private let title: String
    private let totals: () -> Totals?
    private let onCancel: () -> Void
    private var sheet: UIViewController?
    private var revealTask: Task<Void, Never>?
    private var isEnded = false

    init(host: UIViewController, title: String, totals: @escaping () -> Totals?, onCancel: @escaping () -> Void) {
        self.host = host
        self.title = title
        self.totals = totals
        self.onCancel = onCancel
    }

    func start(delay: Duration = .milliseconds(400)) {
        ModalCoordinator.register(self)
        revealTask = Task { [weak self] in
            try? await Task.sleep(for: delay)
            await self?.showWhenClear()
        }
    }

    private func showWhenClear() async {
        while !Task.isCancelled, !isEnded {
            await ModalCoordinator.waitUntilNoQuestion()
            guard !Task.isCancelled, !isEnded, !ModalCoordinator.hasActiveQuestion,
                let host, host.viewIfLoaded?.window != nil
            else { return }
            let presenter = host.topmost
            await ModalCoordinator.settle(presenter)
            guard !Task.isCancelled, !isEnded, !ModalCoordinator.hasActiveQuestion,
                presenter.viewIfLoaded?.window != nil
            else { continue }
            if presenter is QuestionViewController || presenter is UIAlertController
                || presenter.presentedViewController != nil
            {
                try? await Task.sleep(for: .milliseconds(100))
                continue
            }
            let sheet = FittedSheet(WaitingView(title: title, totals: totals, onCancel: onCancel))
            self.sheet = sheet
            await withCheckedContinuation { continuation in
                var resumed = false
                let finish = {
                    guard !resumed else { return }
                    resumed = true
                    continuation.resume()
                }
                presenter.present(sheet, animated: true) { finish() }
                if sheet.presentingViewController == nil {
                    self.sheet = nil
                    finish()
                }
            }
            if isEnded || ModalCoordinator.hasActiveQuestion {
                await dismissSheet()
                if isEnded { return }
                continue
            }
            return
        }
    }

    func hideForQuestion() async {
        revealTask?.cancel()
        await revealTask?.value
        revealTask = nil
        await dismissSheet()
        guard !isEnded else { return }
        revealTask = Task { [weak self] in
            await self?.showWhenClear()
        }
    }

    func end() async {
        isEnded = true
        ModalCoordinator.unregister(self)
        revealTask?.cancel()
        await revealTask?.value
        revealTask = nil
        await dismissSheet()
    }

    private func dismissSheet() async {
        guard let sheet else { return }
        self.sheet = nil
        await ModalCoordinator.dismiss(sheet)
    }
}

extension UIViewController {
    /// Shows that something is going on, and lets the user stop it. Most things are over before
    /// there is a need to.
    func waiting<T: Sendable>(
        _ title: String, totals: @escaping () -> Totals? = { nil }, for work: @escaping () async throws -> T
    ) async throws -> T {
        let task = Task { try await work() }
        let session = WaitingSession(host: self, title: title, totals: totals, onCancel: task.cancel)
        session.start()
        let result = await withTaskCancellationHandler {
            await task.result
        } onCancel: {
            task.cancel()
        }
        await session.end()
        return try result.get()
    }
}
