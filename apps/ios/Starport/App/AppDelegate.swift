import UIKit

@main
final class AppDelegate: UIResponder, UIApplicationDelegate {
    /// Tests bring their own.
    private(set) var context: AppContext?
    private var background: BackgroundTransfers?
    private var files: FilesIntegration?
    private var shortcuts: ShortcutSupport?
    private var cloud: CloudSync?

    func application(
        _ application: UIApplication, didFinishLaunchingWithOptions options: [UIApplication.LaunchOptionsKey: Any]?
    ) -> Bool {
        guard NSClassFromString("XCTestCase") == nil else { return true }
        chooseLanguage()
        let dialogs = QuestionDialogs()
        dialogs.host = { await Scenes.host() }
        let context = AppContext.standard(dialogs: dialogs, keepsTransfers: true)
        context.watchNetwork()
        self.context = context
        background = BackgroundTransfers(app: context)
        files = FilesIntegration(app: context)
        cloud = CloudSync(
            list: context.servers, folder: context.folder, activation: UIApplication.willEnterForegroundNotification)
        Staging.removeLeftovers()
        let transfers = context.transfers
        Staging.removeAbandoned { await transfers.baggage() }
        shortcuts = ShortcutSupport(app: context, isInUse: { !Scenes.visible.isEmpty }) { server, folder in
            guard let main = await Scenes.host() as? MainViewController else { return }
            main.presentedViewController?.dismiss(animated: true)
            main.open(server, folder: folder)
        }
        shortcuts?.register()
        return true
    }

    override func buildMenu(with builder: any UIMenuBuilder) {
        super.buildMenu(with: builder)
        if builder.system == .main { MainMenu.build(with: builder) }
    }
}

enum Scenes {
    static var visible: [UIWindowScene] {
        UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            .filter { [.foregroundActive, .foregroundInactive].contains($0.activationState) }
            .sorted { $0.activationState == .foregroundActive && $1.activationState != .foregroundActive }
    }

    /// Something to ask questions on top of. If the user is elsewhere, this waits until they are back.
    static func host() async -> UIViewController? {
        let arrivals = NotificationCenter.default.notifications(named: UIScene.didActivateNotification)
            .map { _ in }
        if let host = visible.first?.keyWindow?.rootViewController { return host }
        for await _ in arrivals {
            if let host = visible.first?.keyWindow?.rootViewController { return host }
        }
        return nil
    }
}
