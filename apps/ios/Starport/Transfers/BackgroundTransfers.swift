import BackgroundTasks
import StarportCore
import UIKit
import UserNotifications

/// Keeps transfers going after the user has left the app, for as long as iOS allows. What it stops
/// continues when they are back, or when the app is started again.
final class BackgroundTransfers {
    private let app: AppContext
    private let observers = Observers()
    private var time: BackgroundTime?
    private var isAway = false
    /// What was told to wait until the user is back.
    private var held: [Transfer] = []
    /// Transfers active during the current background suspension. The queue takes care of what it keeps, so this
    /// is only about the others.
    private var awayTransfers: Set<ObjectIdentifier> = []
    /// Transfers from the suspension that just ended, eligible for one automatic retry.
    private var pendingResume: Set<ObjectIdentifier> = []
    private var returned: ContinuousClock.Instant?
    private var asking: Task<Void, Never>?
    /// The system's own display of the progress, together with the permission to go on.
    private var continued: (any ContinuedWork)?

    init(app: AppContext) {
        self.app = app
        observers.observe(TransferCenter.didChange, from: app.transfers) { [weak self] _ in self?.update() }
        observers.observe(TransferCenter.didProgress, from: app.transfers) { [weak self] _ in self?.report() }
        observers.observe(TransferCenter.didFail) { [weak self] in
            guard let self, let transfer = $0.object as? Transfer, let returned, .now - returned < .seconds(30)
            else { return }
            retry(transfer)
        }
        observers.observe(UIApplication.didEnterBackgroundNotification) { [weak self] _ in self?.left() }
        observers.observe(UIApplication.willEnterForegroundNotification) { [weak self] _ in self?.cameBack() }
    }

    private var isActive: Bool { !app.transfers.active.isEmpty }
    private var unkept: Set<ObjectIdentifier> {
        Set(app.transfers.active.filter { !$0.isQueued }.map(ObjectIdentifier.init))
    }

    private func update() {
        if isAway {
            awayTransfers.formUnion(unkept)
        } else if !pendingResume.isEmpty {
            let inWindow = returned.map { .now - $0 < .seconds(30) } ?? false
            for transfer in app.transfers.transfers where !transfer.isActive {
                let id = ObjectIdentifier(transfer)
                guard pendingResume.contains(id) else { continue }
                if inWindow, transfer.isSafeToRetry {
                    retry(transfer)
                } else {
                    pendingResume.remove(id)
                }
            }
        }
        // The screen turning off would put the app to sleep.
        UIApplication.shared.isIdleTimerDisabled = isActive
        guard !isActive else { return askToContinue() }
        asking?.cancel()
        asking = nil
        time?.end()
        time = nil
        continued?.finish(held.isEmpty && !app.transfers.transfers.contains(where: \.needsAttention))
        continued = nil
    }

    // MARK: Leaving and coming back

    func left() {
        isAway = true
        pendingResume = []
        awayTransfers = unkept
        guard isActive else { return }
        time = BackgroundTime("Transferring files") { [weak self] in self?.timeIsUp() }
    }

    func cameBack() {
        isAway = false
        returned = .now
        pendingResume = awayTransfers
        awayTransfers = []
        time?.end()
        time = nil
        UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [Self.notice])
        let held = held
        self.held = []
        // Those that would replace or delete something wait for the user instead.
        for transfer in held { app.transfers.retry(transfer, isAutomatic: true) }
        for transfer in app.transfers.transfers where pendingResume.contains(ObjectIdentifier(transfer)) {
            retry(transfer)
        }
        // The last attempt may have come to nothing because the user was away. Only here, as asking again and
        // again would not change the answer.
        asking?.cancel()
        asking = nil
        if isActive { askToContinue() }
    }

    /// Called when the system, or the user by means of it, ends a continued-processing task.
    func continuedExpired() {
        if isAway {
            hold()
        } else {
            app.transfers.pauseAll()
            app.transfers.cancelDirect()
        }
    }

    /// Stops everything in a way that it can go on later.
    private func hold() {
        awayTransfers.formUnion(unkept)
        let active = app.transfers.active
        held += active.filter(\.isQueued)
        active.forEach { $0.suspend() }
    }

    /// Continues eligible non-destructive work that broke off because iOS put the app to sleep.
    private func retry(_ transfer: Transfer) {
        let id = ObjectIdentifier(transfer)
        guard pendingResume.contains(id), transfer.isSafeToRetry else { return }
        pendingResume.remove(id)
        // Not from within the notification that it has just ended.
        Task { app.transfers.retry(transfer, isAutomatic: true) }
    }

    private static let notice = "paused"

    private func timeIsUp() {
        guard isActive, continued == nil else { return }
        hold()
        let content = UNMutableNotificationContent()
        content.title = String(localized: "Transfers are paused")
        content.body = String(localized: "Open Starport to continue.")
        UNUserNotificationCenter.current().add(
            UNNotificationRequest(identifier: Self.notice, content: content, trigger: nil))
    }

    // MARK: Going on

    /// Only for what takes long enough for somebody to leave.
    private func askToContinue() {
        guard asking == nil, continued == nil, !isAway else { return }
        asking = Task { [weak self] in
            try? await Task.sleep(for: .seconds(3))
            guard let self, !Task.isCancelled, isActive, !isAway else { return }
            // Quietly, so that there is no need to bother the user with a question.
            _ = try? await UNUserNotificationCenter.current().requestAuthorization(options: [.provisional, .alert])
            guard !Task.isCancelled, !isAway, #available(iOS 26, *), let status else { return }
            let work = SystemContinuedWork { [weak self] in self?.continuedExpired() }
            if work.begin(status) { continued = work }
        }
    }

    private var status: TransferStatus? { app.transfers.active.last.map(TransferStatus.init) }

    private func report() {
        guard let continued, let status else { return }
        continued.report(status, fraction: app.transfers.progress.fraction)
    }
}

protocol ContinuedWork: AnyObject {
    func report(_ status: TransferStatus, fraction: Double?)
    func finish(_ isSuccess: Bool)
}

@available(iOS 26, *)
private final class SystemContinuedWork: ContinuedWork {
    private var task: BGContinuedProcessingTask?
    private var isOver: Bool?
    private let onStop: () -> Void

    /// `onStop` is called if the user, or the system, wants this to end.
    init(onStop: @escaping () -> Void) { self.onStop = onStop }

    func begin(_ status: TransferStatus) -> Bool {
        let id = "\(Bundle.main.bundleIdentifier ?? "").transfers.\(UUID().uuidString)"
        let scheduler = BGTaskScheduler.shared
        let isKnown = scheduler.register(forTaskWithIdentifier: id, using: .main) { [weak self] task in
            nonisolated(unsafe) let task = task
            MainActor.assumeIsolated {
                guard let self, let task = task as? BGContinuedProcessingTask else {
                    return task.setTaskCompleted(success: true)
                }
                self.start(task)
            }
        }
        guard isKnown else { return false }
        let request = BGContinuedProcessingTaskRequest(identifier: id, title: status.title, subtitle: status.detail)
        // Later is of no use.
        request.strategy = .fail
        do {
            try scheduler.submit(request)
            return true
        } catch {
            NSLog("iOS does not let transfers go on in the background: %@", "\(error)")
            return false
        }
    }

    private func start(_ task: BGContinuedProcessingTask) {
        if let isOver { return task.setTaskCompleted(success: isOver) }
        self.task = task
        task.progress.totalUnitCount = 1000
        task.expirationHandler = { [weak self] in
            Task { @MainActor in
                self?.onStop()
                self?.finish(false)
            }
        }
    }

    func report(_ status: TransferStatus, fraction: Double?) {
        guard let task else { return }
        if let fraction { task.progress.completedUnitCount = Int64(min(fraction, 1) * 999) }
        if task.title != status.title || task.subtitle != status.detail {
            task.updateTitle(status.title, subtitle: status.detail)
        }
    }

    func finish(_ isSuccess: Bool) {
        isOver = isSuccess
        task?.setTaskCompleted(success: isSuccess)
        task = nil
    }
}
