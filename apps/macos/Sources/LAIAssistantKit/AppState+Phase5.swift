import Foundation
import LAICoreClient

extension AppState {
    // MARK: Screen Engine

    public func refreshScreen() async {
        do {
            screen = try await connection.call(Phase5Requests.ScreenStatusGet.self).status
        } catch ConnectionError.notConnected {
            // shown through `phase`
        } catch {
            lastError = Self.describe(error)
        }
    }

    /// Turn screen capture on or off. Off stops the helper and discards every kept capture.
    @discardableResult
    public func setScreenCapture(enabled: Bool) async -> Bool {
        let ok = await updateSettings(["screen.capture_enabled": .bool(enabled)])
        if !enabled { lastScreenCapture = nil }
        await refreshScreen()
        return ok
    }

    /// One capture now; the result (with the text the model would see) is kept in
    /// `lastScreenCapture`.
    @discardableResult
    public func captureScreenNow() async -> ScreenCapturedPayload? {
        let result = await run { [connection] in
            try await connection.call(Phase5Requests.ScreenCaptureNow.self, timeoutMs: 90_000)
        }
        if let result { lastScreenCapture = result }
        await refreshScreen()
        return result
    }

    @discardableResult
    public func clearScreenHistory() async -> Int? {
        let result = await run { [connection] in try await connection.call(Phase5Requests.ScreenClearHistory.self) }
        lastScreenCapture = nil
        await refreshScreen()
        return result?.cleared
    }

    /// Ask macOS for a permission the helper needs (capture must be on). macOS shows its prompt at
    /// most once; after that the user grants it in System Settings.
    @discardableResult
    public func requestScreenPermission(_ permission: NativePermission) async -> ScreenPermissionResultPayload? {
        let result = await run { [connection] in
            try await connection.call(Phase5Requests.ScreenRequestPermission.self,
                                      ScreenRequestPermissionPayload(permission: permission))
        }
        await refreshScreen()
        return result
    }
}
