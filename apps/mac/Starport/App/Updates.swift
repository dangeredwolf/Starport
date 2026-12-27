import AppKit

protocol Updating: AnyObject {
    var waiting: String? { get }
    var isShowing: Bool { get }
    var title: String { get }
    var canCheck: Bool { get }
    var checksAutomatically: Bool { get set }
    var installsAutomatically: Bool { get set }
    func check()
}

#if !MAC_APP_STORE
import Sparkle

/// Looks for new versions of the app, and installs them. Only `Scripts/release.sh` makes apps that do. What
/// people have built themselves should not be replaced behind their back.
final class Updates: NSObject, Updating, SPUStandardUserDriverDelegate {
    /// Whether this app is one of those.
    static var areAvailable: Bool {
        (Bundle.main.object(forInfoDictionaryKey: "SUFeedURL") as? String)?.isEmpty == false
    }

    /// The version that is there, as long as the user has only been told in passing.
    private(set) var waiting: String?
    /// Whether there is a window about it.
    private(set) var isShowing = false
    private let onChange: () -> Void
    private var controller: SPUStandardUpdaterController!

    init(onChange: @escaping () -> Void) {
        self.onChange = onChange
        super.init()
        controller = SPUStandardUpdaterController(
            startingUpdater: true, updaterDelegate: nil, userDriverDelegate: self)
    }

    var title: String {
        waiting.map { String(localized: "Update to Starport \($0)…") } ?? String(localized: "Check for Updates…")
    }
    var canCheck: Bool { controller.updater.canCheckForUpdates }

    /// Also shows what is waiting.
    func check() {
        NSApp.activate()
        controller.checkForUpdates(nil)
    }

    // MARK: Settings

    /// Sparkle keeps these itself, as its own window can change them too.
    var checksAutomatically: Bool {
        get { controller.updater.automaticallyChecksForUpdates }
        set { controller.updater.automaticallyChecksForUpdates = newValue }
    }

    var installsAutomatically: Bool {
        get { controller.updater.automaticallyDownloadsUpdates }
        set { controller.updater.automaticallyDownloadsUpdates = newValue }
    }

    // MARK: SPUStandardUserDriverDelegate

    var supportsGentleScheduledUpdateReminders: Bool { true }

    /// While there is only an icon in the menu bar, a window would come out of nowhere.
    func standardUserDriverShouldHandleShowingScheduledUpdate(
        _ update: SUAppcastItem, andInImmediateFocus immediateFocus: Bool
    ) -> Bool {
        NSApp.activationPolicy() == .regular
    }

    func standardUserDriverWillHandleShowingUpdate(
        _ handleShowingUpdate: Bool, forUpdate update: SUAppcastItem, state: SPUUserUpdateState
    ) {
        change(waiting: handleShowingUpdate ? nil : update.displayVersionString, isShowing: handleShowingUpdate)
    }

    func standardUserDriverDidReceiveUserAttention(forUpdate update: SUAppcastItem) {
        change(waiting: nil, isShowing: true)
    }

    func standardUserDriverWillFinishUpdateSession() { change(waiting: nil, isShowing: false) }

    private func change(waiting: String?, isShowing: Bool) {
        guard (waiting, isShowing) != (self.waiting, self.isShowing) else { return }
        (self.waiting, self.isShowing) = (waiting, isShowing)
        onChange()
    }
}
#endif
