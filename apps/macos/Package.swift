// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "LocalAIAssistant",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "LocalAIAssistant", targets: ["LocalAIAssistant"]),
        .library(name: "LAICoreClient", targets: ["LAICoreClient"]),
        .library(name: "LAIAssistantKit", targets: ["LAIAssistantKit"]),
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
        .testTarget(name: "LAICoreClientTests", dependencies: ["LAICoreClient"]),
        .testTarget(name: "LAIAssistantKitTests", dependencies: ["LAIAssistantKit", "LAICoreClient", "LocalAIAssistant"]),
    ]
)
