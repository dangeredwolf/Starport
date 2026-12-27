import AppKit
import UserNotifications

/// Tells the user, wherever they are, that a file they saved did not make it to the server.
final class Notices {
    private var posted: Set<UUID> = []

    func post(about edit: Edit) {
        let status = EditStatus(edit)
        post(id: edit.copy.id, title: status.title, body: status.detail)
    }

    func post(id: UUID, title: String, body: String, isUrgent: Bool = true) {
        guard !NSApp.isActive else { return }
        if isUrgent { NSApp.requestUserAttention(.informationalRequest) }
        posted.insert(id)
        Task {
            // Asks the first time, when there is a good reason to.
            let center = UNUserNotificationCenter.current()
            guard (try? await center.requestAuthorization(options: [.alert, .sound])) == true,
                posted.contains(id)
            else { return }
            let content = UNMutableNotificationContent()
            content.title = title
            content.body = body
            content.sound = isUrgent ? .default : nil
            try? await center.add(UNNotificationRequest(identifier: id.uuidString, content: content, trigger: nil))
        }
    }

    /// It is no longer true.
    func withdraw(_ edit: Edit) { withdraw(edit.copy.id) }

    func withdraw(_ id: UUID) {
        guard posted.remove(id) != nil else { return }
        UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [id.uuidString])
    }
}
