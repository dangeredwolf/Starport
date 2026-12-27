import Foundation

/// Calls several times per second while there is progress to show. Until then the Mac stays awake.
final class Heartbeat {
    private let reason: String
    private let onBeat: () -> Void
    private var timer: Timer?
    private var activity: (any NSObjectProtocol)?

    init(_ reason: String, onBeat: @escaping () -> Void) {
        self.reason = reason
        self.onBeat = onBeat
    }

    var isRunning = false {
        didSet {
            guard isRunning != oldValue else { return }
            if isRunning {
                let timer = Timer(timeInterval: 0.2, repeats: true) { [weak self] _ in
                    MainActor.assumeIsolated { self?.onBeat() }
                }
                // Also while a menu is open or a window is being resized.
                RunLoop.main.add(timer, forMode: .common)
                self.timer = timer
                activity = ProcessInfo.processInfo.beginActivity(
                    options: [.userInitiated, .idleSystemSleepDisabled], reason: reason)
            } else {
                timer?.invalidate()
                timer = nil
                activity.map(ProcessInfo.processInfo.endActivity)
                activity = nil
            }
        }
    }
}
