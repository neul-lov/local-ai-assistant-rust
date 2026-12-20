// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "LocalAIAssistant",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "LocalAIAssistant", targets: ["LocalAIAssistant"]),
        .library(name: "LAICoreClient", targets: ["LAICoreClient"]),
        .library(name: "LAIAssistantKit", targets: ["LAIAssistantKit"]),
        .executable(name: "LAINativeHelper", targets: ["LAINativeHelper"]),
    ],
    targets: [
        // IPC wire models (Codable), framing, Unix socket transport, token handling,
        // core process launcher. Foundation-only, no UI.
        .target(name: "LAICoreClient"),
        // App logic without views: connection supervisor (actor), main-actor app state,
        // chat streaming, power (sleep/wake) forwarding, global hotkeys, login item.
        .target(name: "LAIAssistantKit", dependencies: ["LAICoreClient"]),
        // SwiftUI menu bar application: chat, floating panel, dashboard, settings.
        .executableTarget(name: "LocalAIAssistant", dependencies: ["LAIAssistantKit", "LAICoreClient"]),
        // Phase 5 Screen Engine helper: ScreenCaptureKit frames, Vision OCR, Accessibility (password
        // fields), difference hash. The core starts it only while screen capture is on.
        .target(name: "LAINativeHelperKit"),
        .executableTarget(name: "LAINativeHelper", dependencies: ["LAINativeHelperKit"]),
        .testTarget(name: "LAICoreClientTests", dependencies: ["LAICoreClient"]),
        .testTarget(name: "LAIAssistantKitTests", dependencies: ["LAIAssistantKit", "LAICoreClient", "LocalAIAssistant", "LAINativeHelper"]),
        .testTarget(name: "LAINativeHelperKitTests", dependencies: ["LAINativeHelperKit", "LAINativeHelper"]),
    ]
)
