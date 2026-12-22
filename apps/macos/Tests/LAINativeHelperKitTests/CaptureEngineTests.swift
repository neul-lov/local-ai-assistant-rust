import CoreGraphics
import Foundation
import Testing
@testable import LAINativeHelperKit

// The capture pipeline's privacy order with fakes for the system parts (window list, TCC,
// ScreenCaptureKit, Accessibility, Vision): what must NOT happen is asserted through call counts.

@Suite("Capture engine privacy rules")
struct CaptureEngineTests {
    let all = NativePermissions(screenRecording: true, accessibility: true)

    private func makeEngine(fronts: [FrontmostApp], permissions: NativePermissions? = nil, secure: [CGRect] = [],
                        image: CGImage? = nil, calls: Calls) -> (CaptureEngine, FakeFrames) {
        let frames = FakeFrames(image: image ?? renderText(["Hello from Safari"]), calls: calls)
        let engine = CaptureEngine(permissions: FakePermissions(granted: permissions ?? all),
                                   frontmost: FakeFrontmost(fronts, calls: calls),
                                   secureFields: FakeSecureFields(frames: secure),
                                   frames: frames, recognizer: FakeRecognizer(calls: calls))
        return (engine, frames)
    }

    @Test func excludedFrontmostAppIsSkippedBeforeAnyPixelIsRead() async throws {
        let calls = Calls()
        let (engine, _) = makeEngine(fronts: [app("com.apple.Passwords")], calls: calls)
        let result = try await engine.capture(CaptureRequest(excludedBundleIDs: ["com.apple.passwords"], redactSecureFields: true))
        #expect(result.outcome == .excluded)
        #expect(result.text == nil && result.perceptualHash == nil)
        #expect(calls.count("capture") == 0)
        #expect(calls.count("ocr") == 0)
    }

    @Test func excludedAppsAreFilteredOutOfTheFrame() async throws {
        let calls = Calls()
        let (engine, frames) = makeEngine(fronts: [app("com.apple.Safari")], calls: calls)
        _ = try await engine.capture(CaptureRequest(excludedBundleIDs: ["com.apple.keychainaccess"], redactSecureFields: false))
        #expect(frames.lastExcluded == ["com.apple.keychainaccess"])
    }

    @Test func switchingToAnExcludedAppDuringTheCaptureDiscardsTheFrame() async throws {
        let calls = Calls()
        let (engine, _) = makeEngine(fronts: [app("com.apple.Safari"), app("com.apple.Passwords")], calls: calls)
        let result = try await engine.capture(CaptureRequest(excludedBundleIDs: ["com.apple.Passwords"], redactSecureFields: false))
        #expect(result.outcome == .excluded)
        #expect(result.text == nil)
        #expect(calls.count("ocr") == 0)
    }

    @Test func switchingToAnotherAppDuringCaptureDiscardsTheFrameAndRetakesIt() async throws {
        let calls = Calls()
        // Attempt 1 sees Safari, then Mail after the frame was taken; attempt 2 sees Mail both times.
        let (engine, frames) = makeEngine(fronts: [app("com.apple.Safari", pid: 77), app("com.apple.Mail", pid: 88),
                                                 app("com.apple.Mail", pid: 88), app("com.apple.Mail", pid: 88)], calls: calls)
        let result = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: true))
        #expect(result.outcome == .captured)
        #expect(result.frontmost.bundleID == "com.apple.Mail")
        #expect(frames.lastExcluded == [])
        #expect(calls.count("capture") == 2, "the first (unmasked) frame is discarded and taken again")
        #expect(calls.count("ocr") == 1)
    }

    @Test func aCaptureThatKeepsChangingAppsIsRefusedInsteadOfLeaking() async throws {
        let calls = Calls()
        let safari = app("com.apple.Safari", pid: 77)
        let mail = app("com.apple.Mail", pid: 88)
        let (engine, _) = makeEngine(fronts: [safari, mail, safari, mail, safari, mail], calls: calls)
        do {
            _ = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: true))
            Issue.record("expected capture_unstable")
        } catch let error as HelperError {
            #expect(error.code == "capture_unstable")
        }
        #expect(calls.count("capture") == CaptureEngine.maxCaptureAttempts)
        #expect(calls.count("ocr") == 0)
    }

    @Test func missingPermissionsStopBeforeCapturing() async throws {
        let calls = Calls()
        let (noRecording, _) = makeEngine(fronts: [app("com.apple.Safari")],
                                      permissions: NativePermissions(screenRecording: false, accessibility: true), calls: calls)
        await #expect(throws: HelperError("permission_denied", "Screen Recording permission is not granted")) {
            try await noRecording.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false))
        }
        let (noAX, _) = makeEngine(fronts: [app("com.apple.Safari")],
                               permissions: NativePermissions(screenRecording: true, accessibility: false), calls: calls)
        do {
            _ = try await noAX.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: true))
            Issue.record("expected accessibility_required")
        } catch let error as HelperError {
            #expect(error.code == "accessibility_required")
        }
        #expect(calls.count("capture") == 0)
        // without redaction, Accessibility is not needed
        let result = try await noAX.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false))
        #expect(result.outcome == .captured)
    }

    @Test func appsTheUserDidNotAllowAreNeverInTheFrame() async throws {
        let calls = Calls()
        let safari = app("com.apple.Safari", pid: 1), mail = app("com.apple.Mail", pid: 2)
        let notes = app("com.apple.Notes", pid: 3), stuck = app("com.example.stuck", pid: 4)
        let nameless = FrontmostApp(bundleID: nil, name: "tool", pid: 5), excluded = app("com.apple.Passwords", pid: 6)
        let request = CaptureRequest(excludedBundleIDs: ["com.apple.Passwords"], redactSecureFields: true)
        func engine(front: FrontmostApp) -> (CaptureEngine, FakeFrames) {
            let frames = FakeFrames(image: renderText(["Hello"]), calls: calls)
            return (CaptureEngine(
                permissions: FakePermissions(granted: all, denied: ["com.apple.Mail"]),
                frontmost: FakeFrontmost([front], background: [mail, notes, stuck, nameless, excluded], calls: calls),
                secureFields: FakeSecureFields(frames: [CGRect(x: 10, y: 10, width: 50, height: 20)], silent: [4]),
                frames: frames, recognizer: FakeRecognizer(calls: calls)), frames)
        }
        // In front: nothing is captured of an app that is not allowed, does not answer, or has no id.
        for front in [mail, stuck, nameless] {
            let result = try await engine(front: front).0.capture(request)
            #expect(result.outcome == .excluded && result.text == nil)
        }
        #expect(calls.count("capture") == 0)
        // In the background: left out, and the password fields of the others are blacked out too.
        let (allowed, frames) = engine(front: safari)
        let result = try await allowed.capture(request)
        #expect(result.outcome == .captured)
        #expect(frames.lastOnlyPIDs == [1, 3])
        #expect(result.redactedFields == 2)
        // Redaction knowingly off: the whole screen, as before.
        _ = try await allowed.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false))
        #expect(frames.lastOnlyPIDs == nil)
    }

    @Test func unchangedFramesSkipOCR() async throws {
        let calls = Calls()
        let image = renderText(["Inbox (3)"])
        let (engine, _) = makeEngine(fronts: [app("com.apple.Mail")], image: image, calls: calls)
        let first = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false))
        #expect(first.outcome == .captured)
        #expect(first.text == "recognized")
        let hash = try #require(first.perceptualHash)
        let second = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false, previousHash: hash))
        #expect(second.outcome == .unchanged)
        #expect(second.text == nil)
        #expect(second.perceptualHash == hash)
        #expect(calls.count("ocr") == 1)
        // a different previous frame: read again
        let far = DifferenceHash.hex(~(DifferenceHash.parse(hash) ?? 0))
        let third = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: false, previousHash: far))
        #expect(third.outcome == .captured)
        #expect(calls.count("ocr") == 2)
    }

    @Test func passwordFieldsAreBlackedOutAndCounted() async throws {
        let calls = Calls()
        let (engine, _) = makeEngine(fronts: [app("com.apple.Safari")], secure: [CGRect(x: 10, y: 10, width: 200, height: 30)],
                                 calls: calls)
        let result = try await engine.capture(CaptureRequest(excludedBundleIDs: [], redactSecureFields: true))
        #expect(result.redactedFields == 1)
        #expect(result.width != nil && result.displayID == 1)
    }

    @Test func requestDecodesTheCoreWireForm() throws {
        let json = #"{"excluded_bundle_ids":["a.b"],"redact_secure_fields":true,"extract_text":true,"previous_hash":null,"unchanged_distance":4,"max_text_chars":20000}"#
        let request = try JSONDecoder().decode(CaptureRequest.self, from: Data(json.utf8))
        #expect(request == CaptureRequest(excludedBundleIDs: ["a.b"], redactSecureFields: true))
        #expect(request.excludes(app("A.B")))
        #expect(!request.excludes(FrontmostApp(bundleID: nil, name: nil, pid: nil)))
    }

    @Test func resultEncodesOnlyTheCoreKeys() throws {
        let result = CaptureResult(outcome: .captured, frontmost: app("com.apple.Safari"), perceptualHash: "00000000000000ff",
                                   displayID: 1, width: 10, height: 10, text: "x", redactedFields: 0)
        let object = try JSONSerialization.jsonObject(with: JSONEncoder().encode(result)) as! [String: Any]
        #expect(Set(object.keys) == ["outcome", "frontmost", "perceptual_hash", "display_id", "width", "height", "text", "redacted_fields"])
        let front = object["frontmost"] as! [String: Any]
        #expect(Set(front.keys) == ["bundle_id", "name", "pid"])
    }
}

@Suite("Helper request loop")
struct HelperServerTests {
    private func server(_ fronts: [FrontmostApp] = [app("com.apple.Safari")]) -> HelperServer {
        let calls = Calls()
        return HelperServer(engine: CaptureEngine(
            permissions: FakePermissions(granted: NativePermissions(screenRecording: true, accessibility: false)),
            frontmost: FakeFrontmost(fronts, calls: calls), secureFields: FakeSecureFields(frames: []),
            frames: FakeFrames(image: renderText(["x"]), calls: calls), recognizer: FakeRecognizer(calls: calls)))
    }

    private func reply(_ server: HelperServer, _ line: String) async throws -> ([String: Any], Bool) {
        let (data, exit) = try #require(await server.respond(to: Data(line.utf8)))
        #expect(data.last == 0x0A)
        #expect(data.dropLast().contains(0x0A) == false)
        return (try JSONSerialization.jsonObject(with: data) as! [String: Any], exit)
    }

    @Test func helloPermissionsFrontmostAndShutdown() async throws {
        let s = server()
        let (hello, _) = try await reply(s, #"{"id":1,"op":"hello","args":{}}"#)
        #expect(hello["id"] as? Int == 1 && hello["ok"] as? Bool == true)
        let result = hello["result"] as! [String: Any]
        #expect(result["protocol"] as? Int == helperProtocolVersion)
        let (perms, _) = try await reply(s, #"{"id":2,"op":"permissions","args":{}}"#)
        #expect((perms["result"] as! [String: Any])["accessibility"] as? Bool == false)
        let (front, _) = try await reply(s, #"{"id":3,"op":"frontmost","args":{}}"#)
        #expect((front["result"] as! [String: Any])["bundle_id"] as? String == "com.apple.Safari")
        let (granted, _) = try await reply(s, #"{"id":4,"op":"request_permission","args":{"permission":"accessibility"}}"#)
        #expect((granted["result"] as! [String: Any])["granted"] as? Bool == true)
        let (bye, exit) = try await reply(s, #"{"id":5,"op":"shutdown","args":{}}"#)
        #expect(bye["ok"] as? Bool == true && exit)
    }

    @Test func errorsAreStructured() async throws {
        let s = server()
        let (unknown, _) = try await reply(s, #"{"id":7,"op":"format_disk","args":{}}"#)
        #expect(unknown["ok"] as? Bool == false)
        #expect((unknown["error"] as! [String: Any])["code"] as? String == "invalid")
        let (bad, _) = try await reply(s, #"{"id":8,"op":"capture","args":{"redact_secure_fields":"yes"}}"#)
        #expect((bad["error"] as! [String: Any])["code"] as? String == "invalid")
        // redaction on without Accessibility
        let capture = #"{"id":9,"op":"capture","args":{"excluded_bundle_ids":[],"redact_secure_fields":true,"extract_text":true,"previous_hash":null,"unchanged_distance":4,"max_text_chars":100}}"#
        let (denied, _) = try await reply(s, capture)
        #expect((denied["error"] as! [String: Any])["code"] as? String == "accessibility_required")
        #expect(await s.respond(to: Data("not json".utf8)) == nil)
    }
}
