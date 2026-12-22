import Foundation
import LAICoreClient
@preconcurrency import UserNotifications

/// Posts a notification the core pushed as a macOS notification. Injectable so tests (and a
/// build without an app bundle, where the notification center is unavailable) can swap it.
@MainActor
public protocol UserNotifier: AnyObject {
    func post(_ notification: UIPushNotification)
}

/// The real notifier: `UNUserNotificationCenter`, available only when running from an app bundle.
/// Text is the core's (already neutralized); it is shown as plain text and never acted on.
@MainActor
public final class SystemUserNotifier: UserNotifier {
    private var authorized: Bool?

    /// nil when the process has no bundle identifier (`swift run`, tests): the notification center
    /// cannot be used there.
    public static func makeIfAvailable() -> SystemUserNotifier? {
        Bundle.main.bundleIdentifier == nil ? nil : SystemUserNotifier()
    }

    private init() {}

    public func post(_ notification: UIPushNotification) {
        let content = UNMutableNotificationContent()
        content.title = String(coreText(notification.title).prefix(120))
        content.body = String(coreText(notification.body).prefix(400))
        content.threadIdentifier = notification.kind.rawValue
        if notification.kind == .approvalRequired {
            content.interruptionLevel = .timeSensitive
            content.sound = .default
        }
        let request = UNNotificationRequest(identifier: notification.id.uuidString, content: content, trigger: nil)
        Task { @MainActor in
            let center = UNUserNotificationCenter.current()
            if authorized == nil {
                authorized = (try? await center.requestAuthorization(options: [.alert, .sound])) ?? false
            }
            guard authorized == true else { return }
            try? await center.add(request)
        }
    }
}

extension AppState {
    /// Most recent pushed notifications kept for the UI.
    static let maxKeptNotifications = 50

    func startUIWatcher() {
        guard uiWatcher == nil else { return }
        let stream = connection.uiNotifications()
        uiWatcher = Task { [weak self] in
            for await notification in stream {
                guard let self else { return }
                await self.handle(notification)
            }
        }
    }

    /// Handles one pushed notification once (dedupe by seq), refreshes what it is about, posts a
    /// macOS notification when the core says `ui.show_notifications` is on, then acknowledges it.
    func handle(_ notification: UIPushNotification) async {
        await connection.noteUISeq(notification.seq)
        guard !handledNotificationSeqs.contains(notification.seq) else {
            await ack([notification.seq])
            return
        }
        handledNotificationSeqs.insert(notification.seq)
        if handledNotificationSeqs.count > 2000, let oldest = handledNotificationSeqs.min() {
            handledNotificationSeqs.remove(oldest)
        }
        notifications.append(notification)
        if notifications.count > Self.maxKeptNotifications {
            notifications.removeFirst(notifications.count - Self.maxKeptNotifications)
        }
        if notification.showSystemNotification && notification.expiresAt > Date() {
            notifier?.post(notification)
        }
        switch notification.kind {
        case .approvalRequired, .approvalResolved: await refreshDashboard()
        case .taskUpdate: await refreshAgents()
        case .browser: await refreshBrowser()
        case .system: break
        }
        await ack([notification.seq])
    }

    private func ack(_ seqs: [Int]) async {
        _ = try? await connection.call(Phase4Requests.UIAck.self, UIAckPayload(seqs: seqs), timeoutMs: 10_000)
    }

    public func clearNotifications() { notifications.removeAll() }

    // MARK: browser

    public func refreshBrowser() async {
        do {
            browser = try await connection.call(Phase4Requests.BrowserSessions.self).status
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            report(error)
        }
    }

    public func closeBrowserSession(_ id: UUID) async {
        _ = await run { [connection] in
            try await connection.call(Phase4Requests.BrowserCloseSession.self, BrowserCloseSessionPayload(sessionID: id))
        }
        await refreshBrowser()
    }
}
