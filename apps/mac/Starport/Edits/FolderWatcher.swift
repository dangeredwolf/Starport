import CoreServices
import Foundation

/// Says when anything in a folder changes, however deep. Not what changed: apps save files in so
/// many ways that it is safer to look for oneself.
final class FolderWatcher {
    private let onEvent: () -> Void
    nonisolated(unsafe) private var stream: FSEventStreamRef?

    init(_ folder: URL, onEvent: @escaping () -> Void) {
        self.onEvent = onEvent
        var context = FSEventStreamContext(
            version: 0, info: Unmanaged.passUnretained(self).toOpaque(), retain: nil, release: nil,
            copyDescription: nil)
        stream = FSEventStreamCreate(
            nil,
            { _, info, _, _, _, _ in
                nonisolated(unsafe) let info = info
                MainActor.assumeIsolated {
                    guard let info else { return }
                    Unmanaged<FolderWatcher>.fromOpaque(info).takeUnretainedValue().onEvent()
                }
            }, &context, [folder.path] as CFArray, FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
            0.1, FSEventStreamCreateFlags(kFSEventStreamCreateFlagNoDefer))
        guard let stream else { return }
        FSEventStreamSetDispatchQueue(stream, .main)
        FSEventStreamStart(stream)
    }

    /// Has to be called on the main thread, where events arrive, before letting go of this.
    func stop() {
        guard let stream else { return }
        FSEventStreamStop(stream)
        FSEventStreamInvalidate(stream)
        FSEventStreamRelease(stream)
        self.stream = nil
    }

    deinit {
        assert(stream == nil, "stop() was not called")
    }
}
