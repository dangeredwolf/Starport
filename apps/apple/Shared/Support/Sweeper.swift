import Foundation

/// Knows when things that are done should leave a list by themselves, which is up to the user.
final class Sweeper {
    /// Called when it may be time, and when the user has changed their mind.
    var onSweep: () -> Void = {}
    private var next: Task<Void, Never>?
    private let observers = Observers()

    init() {
        observers.observe(Preferences.didChange) { [weak self] _ in self?.onSweep() }
    }

    /// Those that have been there for long enough. Comes back for the others.
    func sweep<T>(_ done: [T], since: (T) -> ContinuousClock.Instant?) -> [T] {
        next?.cancel()
        next = nil
        guard let delay = Preferences.clearDelay else { return [] }
        let now = ContinuousClock.now
        let ends = done.compactMap { thing in since(thing).map { (thing, $0 + delay) } }
        if let soonest = ends.map(\.1).filter({ $0 > now }).min() {
            next = Task { [weak self] in
                try? await Task.sleep(until: soonest, clock: .continuous)
                guard !Task.isCancelled else { return }
                self?.onSweep()
            }
        }
        return ends.filter { $0.1 <= now }.map(\.0)
    }
}
