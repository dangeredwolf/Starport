import AppKit
import ServiceManagement
import StarportCore

/// Has macOS open Starport when the user logs in, if they want that.
enum LoginItem {
    private static var service: SMAppService { .mainApp }

    /// Whether macOS waits for the user to allow it, or they do not.
    static var needsApproval: Bool { service.status == .requiresApproval }

    /// Only while the app is being launched.
    static var hasLaunchedUs: Bool {
        guard let event = NSAppleEventManager.shared().currentAppleEvent, event.eventID == kAEOpenApplication
        else { return false }
        return event.paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue == keyAELaunchedAsLogInItem
    }

    /// Does what the settings say.
    static func update() {
        let isWanted = Preferences.settings.launch != .never
        do {
            switch service.status {
            case .enabled, .requiresApproval: if !isWanted { try service.unregister() }
            default: if isWanted { try service.register() }
            }
        } catch {
            NSLog("Cannot change what opens at login: %@", "\(error)")
        }
    }

    /// Somebody may have removed it in System Settings. Then our settings have to follow.
    static func reconcile() {
        if Preferences.settings.launch != .never, service.status == .notRegistered {
            Preferences.change(.launch(value: .never))
        }
    }

    static func openSystemSettings() { SMAppService.openSystemSettingsLoginItems() }
}
