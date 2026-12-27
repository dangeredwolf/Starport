import StarportCore
import UIKit

final class SceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?
    private var main: MainViewController?
    private var context: AppContext? { (UIApplication.shared.delegate as? AppDelegate)?.context }

    func scene(_ scene: UIScene, willConnectTo session: UISceneSession, options: UIScene.ConnectionOptions) {
        guard let scene = scene as? UIWindowScene, let context else { return }
        let main = MainViewController(app: context)
        self.main = main
        let window = UIWindow(windowScene: scene)
        window.rootViewController = main
        window.makeKeyAndVisible()
        self.window = window
        if let url = options.urlContexts.first?.url {
            main.open(url)
        } else if let activity = options.userActivities.first ?? session.stateRestorationActivity {
            main.restore(activity)
        }
    }

    func scene(_ scene: UIScene, openURLContexts contexts: Set<UIOpenURLContext>) {
        for context in contexts { main?.open(context.url) }
    }

    func scene(_ scene: UIScene, continue activity: NSUserActivity) { main?.restore(activity) }

    func stateRestorationActivity(for scene: UIScene) -> NSUserActivity? { main?.activity }

    func sceneWillEnterForeground(_ scene: UIScene) {
        // Whatever was open when the app was suspended is most likely dead by now.
        context?.networkChanged()
    }
}
