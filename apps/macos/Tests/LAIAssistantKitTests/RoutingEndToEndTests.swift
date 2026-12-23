import AppKit
import Foundation
import SwiftUI
import Testing
@testable import LAIAssistantKit
@testable import LocalAIAssistant
import LAICoreClient

// Hybrid model routing through the app layer against the real core, without a cloud provider: no key
// is saved and nothing leaves the Mac. The cloud side runs against a local stand-in in
// `lai-core/tests/e2e_routing.rs`.

@Suite("Hybrid routing against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct RoutingEndToEndTests {
    @Test func localModelsLoadWhenNeededAndTheChatShowsWhoAnswered() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.refreshRouting()
            #expect(state.routingMode == .hybrid)
            #expect(state.routing?.cloud.state == .notConfigured)
            #expect(state.routing?.cloud.keySaved == false)
            #expect(!state.canAnswer, "no model is set up")

            let model = try h.modelID(state, "tiny.gguf")
            #expect(await state.updateSettings([
                "routing.worker_model_id": .string(model),
                "inference.context_length": .number(2048),
                "inference.max_response_length": .number(24),
            ]))
            await state.refreshRouting()
            #expect(state.canAnswer)
            #expect(state.routing?.worker.state == .unloaded)

            await state.send("Hello")
            let reply = try #require(state.transcript.last)
            #expect(reply.role == .assistant, "\(state.lastError ?? "")")
            #expect(reply.route?.tier == .heavyLocal)
            #expect(reply.route?.modelID == model)
            #expect(!reply.keptLocal)
            try await waitFor("the large model to leave") {
                await state.refreshRouting()
                return state.routing?.worker.state == .unloaded
            }
        }
    }

    @Test func aPersonalMessageSaysThatTheChatNowStaysHere() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let model = try h.modelID(state, "tiny.gguf")
            #expect(await state.updateSettings([
                "routing.worker_model_id": .string(model),
                "inference.context_length": .number(2048),
                "inference.max_response_length": .number(24),
            ]))
            await state.send("Hello")
            let sending = Task { await state.send("내 통장 잔고 정리 도와줘") }
            var waits: Set<String> = []
            while state.transcript.filter({ $0.role == .assistant }).count < 2 || state.isGenerating {
                waits.insert(state.replyWait.label)
                try await Task.sleep(for: .milliseconds(20))
            }
            await sending.value
            #expect(!waits.isEmpty)
            try await waitFor("the note") { state.transcript.last?.keptLocal == true }
            #expect(state.transcript.filter(\.keptLocal).count == 1)
            await state.send("고마워")
            try await Task.sleep(for: .milliseconds(300))
            #expect(state.transcript.last?.keptLocal == false, "said once")
        }
    }

    @Test func aChatCanBeKeptOnThisMac() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            let model = try h.modelID(state, "tiny.gguf")
            #expect(await state.updateSettings([
                "routing.worker_model_id": .string(model),
                "inference.context_length": .number(2048),
                "inference.max_response_length": .number(24),
            ]))
            // In an empty chat the mark can be taken back.
            await state.keepChatLocal()
            #expect(state.chatIsLocalOnly && state.canUndoLocalOnly)
            await state.keepChatLocal()
            #expect(!state.chatIsLocalOnly)
            await state.keepChatLocal()
            await state.send("Hello")
            #expect(state.chatIsLocalOnly && !state.canUndoLocalOnly)
            await state.refreshSessions()
            #expect(state.currentSession?.localOnly == true)
            // A new chat starts without it, and can be marked after the first reply.
            await state.newSession()
            #expect(!state.chatIsLocalOnly)
            await state.send("Hello again")
            #expect(!state.chatIsLocalOnly)
            await state.keepChatLocal()
            #expect(state.chatIsLocalOnly, "\(state.lastError ?? "")")
        }
    }

    @Test func routingViewsRender() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()
            await state.setChatOpen(true)
            await state.setChatOpen(false)
            #expect(state.lastError == nil)
            let routes = [
                RouteTaken(tier: .cloudFree, modelID: "test-model", fellBack: false, reason: "cloud"),
                RouteTaken(tier: .tinyLocal, modelID: "small", fellBack: false, reason: "small_talk"),
                RouteTaken(tier: .heavyLocal, modelID: "large", fellBack: true, reason: "rate_limited"),
            ]
            for appearance in [NSAppearance.Name.aqua, .darkAqua] {
                let bar = await ReadabilityRenderTests.render(RouteBar(state: state), width: 400, appearance: appearance, name: "route-bar")
                #expect(bar.height > 10 && bar.height < 60, "one line")
                for route in routes {
                    let label = await ReadabilityRenderTests.render(RouteLabel(route: route), width: 200, appearance: appearance, name: "route-\(route.tier.rawValue)")
                    #expect(label.height > 10)
                }
                let form = Form { RoutingSettings(state: state) }.formStyle(.grouped).frame(height: 700)
                let settings = await ReadabilityRenderTests.render(form, width: 700, appearance: appearance, name: "routing-settings")
                #expect(settings.height > 100)
            }
        }
    }
}
