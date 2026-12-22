import Foundation
import Testing
@testable import LAICoreClient

let clientTypes = ["auth.hello", "system.ping", "system.health", "request.cancel", "storage.backup"]
    + CoreRequests.all.map { $0.type }
let serverTypes = [
    "auth.ok", "system.pong", "system.health_report", "request.cancel_ack", "storage.backup_result", "error",
] + Array(Set(CoreRequests.all.map { $0.responseType })) + Array(CoreEvents.all)

@Suite("Wire protocol Codable models")
struct WireProtocolTests {
    @Test("every committed example has a Swift model", arguments: [clientTypes + serverTypes])
    func examplesAreCovered(types: [String]) throws {
        let files = try FileManager.default.contentsOfDirectory(atPath: Repo.examplesDir.path)
            .filter { $0.hasSuffix(".json") }
            .map { String($0.dropLast(5)) }
        #expect(Set(files) == Set(types))
    }

    @Test("client examples decode and round-trip", arguments: clientTypes)
    func clientRoundTrip(type: String) throws {
        let data = try Repo.example(type)
        let envelope = try WireJSON.decoder().decode(ClientEnvelope.self, from: data)
        #expect(envelope.body.type == type)
        let reencoded = try WireJSON.encoder().encode(envelope)
        let again = try WireJSON.decoder().decode(ClientEnvelope.self, from: reencoded)
        #expect(again == envelope)
        #expect(try normalized(reencoded) == normalized(data))
    }

    @Test("server examples decode and round-trip", arguments: serverTypes)
    func serverRoundTrip(type: String) throws {
        let data = try Repo.example(type)
        let envelope = try WireJSON.decoder().decode(ServerEnvelope.self, from: data)
        #expect(envelope.body.type == type)
        let reencoded = try WireJSON.encoder().encode(envelope)
        let again = try WireJSON.decoder().decode(ServerEnvelope.self, from: reencoded)
        #expect(again == envelope)
        #expect(try normalized(reencoded) == normalized(data))
    }

    @Test func decodedFieldsMatchExample() throws {
        let pong = try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("system.pong"))
        guard case .pong(let payload) = pong.body else { Issue.record("not a pong"); return }
        #expect(pong.requestID == UUID(uuidString: "6f1c2d3e-4b5a-4c6d-8e7f-0123456789ab"))
        #expect(payload.nonce == "n-1")
        let error = try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("error"))
        guard case .error(let err) = error.body else { Issue.record("not an error"); return }
        #expect(err.code == .timeout)
        #expect(err.retryable)
        #expect(err.details["timeout_ms"] == .number(2000))
    }

    @Test func encodesSnakeCaseLowercaseUUIDAndMicroseconds() throws {
        let id = UUID(uuidString: "6F1C2D3E-4B5A-4C6D-8E7F-0123456789AB")!
        let date = Date(timeIntervalSince1970: 1_797_586_215.123456)
        let envelope = ClientEnvelope(
            requestID: id, timestamp: date, timeoutMs: 1500,
            body: .cancel(CancelPayload(targetRequestID: id))
        )
        let object = try Repo.jsonObject(try WireJSON.encoder().encode(envelope))
        #expect(object["protocol_version"] as? Int == 1)
        #expect(object["type"] as? String == "request.cancel")
        #expect(object["request_id"] as? String == "6f1c2d3e-4b5a-4c6d-8e7f-0123456789ab")
        #expect(object["timeout_ms"] as? Int == 1500)
        let ts = try #require(object["timestamp"] as? String)
        #expect(ts.hasSuffix("Z"))
        #expect(ts.split(separator: ".").last?.count == 7)  // 6 digits + Z
        let payload = try #require(object["payload"] as? [String: Any])
        #expect(Set(payload.keys) == ["target_request_id"])
    }

    @Test func rejectsUnsupportedProtocolVersion() throws {
        var object = try Repo.jsonObject(Repo.example("system.pong"))
        object["protocol_version"] = 2
        #expect(throws: CoreClientError.unsupportedProtocolVersion(2)) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func rejectsUnknownMessageType() throws {
        var object = try Repo.jsonObject(Repo.example("system.pong"))
        object["type"] = "system.bogus"
        #expect(throws: CoreClientError.unknownMessageType("system.bogus")) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func rejectsUnknownEnvelopeKey() throws {
        var object = try Repo.jsonObject(Repo.example("system.ping"))
        object["extra"] = true
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ClientEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func rejectsUnknownPayloadKey() throws {
        var object = try Repo.jsonObject(Repo.example("system.health_report"))
        var payload = object["payload"] as! [String: Any]
        payload["surprise"] = 1
        object["payload"] = payload
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func rejectsUnknownComponentKey() throws {
        var object = try Repo.jsonObject(Repo.example("system.health_report"))
        var payload = object["payload"] as! [String: Any]
        var components = payload["components"] as! [[String: Any]]
        components[0]["extra"] = "x"
        payload["components"] = components
        object["payload"] = payload
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func rejectsMissingRequiredField() throws {
        var object = try Repo.jsonObject(Repo.example("auth.ok"))
        var payload = object["payload"] as! [String: Any]
        payload.removeValue(forKey: "max_frame_bytes")
        object["payload"] = payload
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        }
    }

    /// Without a Chromium on the Mac the core reports no backend; the app must stay connected.
    @Test func browserStatusWithoutABrowserDecodes() throws {
        var object = try Repo.jsonObject(Repo.example("browser.sessions_result"))
        var payload = object["payload"] as! [String: Any]
        var status = payload["status"] as! [String: Any]
        status["available"] = false
        status["backend"] = NSNull()
        status["executable"] = NSNull()
        payload["status"] = status
        object["payload"] = payload
        _ = try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
    }

    @Test func rejectsEmptyPayloadWithContent() throws {
        var object = try Repo.jsonObject(Repo.example("system.health"))
        object["payload"] = ["x": 1]
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ClientEnvelope.self, from: try Repo.data(object))
        }
    }

    @Test func unknownErrorCodeIsPreserved() throws {
        var object = try Repo.jsonObject(Repo.example("error"))
        var payload = object["payload"] as! [String: Any]
        payload["code"] = "FUTURE_CODE"
        object["payload"] = payload
        let env = try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(object))
        guard case .error(let err) = env.body else { Issue.record("not an error"); return }
        #expect(err.code == .unknown("FUTURE_CODE"))
        let back = try Repo.jsonObject(try WireJSON.encoder().encode(env))
        #expect((back["payload"] as? [String: Any])?["code"] as? String == "FUTURE_CODE")
    }

    @Test func errorCodesMatchExportedSchema() throws {
        let url = Repo.root.appendingPathComponent("schemas/ipc/v1/error_codes.schema.json")
        let schema = try Repo.jsonObject(Data(contentsOf: url))
        let exported = try #require(findEnum(in: schema))
        #expect(Set(exported) == Set(ErrorCode.allKnown.map(\.rawValue)))
        for code in ErrorCode.allKnown {
            if case .unknown = code { Issue.record("known code \(code) decoded as unknown") }
            #expect(ErrorCode(rawValue: code.rawValue) == code)
        }
    }

    @Test func datesParseWithOffsetsAndFractions() throws {
        let base = try #require(WireJSON.parseDate("2026-12-18T09:30:15Z"))
        #expect(WireJSON.parseDate("2026-12-18T18:30:15+09:00") == base)
        let micro = try #require(WireJSON.parseDate("2026-12-18T09:30:15.123456Z"))
        #expect(abs(micro.timeIntervalSince(base) - 0.123456) < 1e-6)
        #expect(WireJSON.parseDate("2026-12-18T09:30:15.123456789Z") != nil)
        #expect(WireJSON.parseDate("2026-12-18T09:30:15") == nil, "naive timestamps are rejected")
        #expect(WireJSON.parseDate("2026-12-18 09:30:15Z") == nil)
        #expect(WireJSON.parseDate("not a date") == nil)
        #expect(WireJSON.parseDate(WireJSON.formatDate(micro)) == micro)
    }

    @Test func formatDateCarriesRoundedMicroseconds() {
        let date = Date(timeIntervalSince1970: 1_797_586_215.9999996)
        // rounds up into the next second, which (like the core) is written without a fraction
        #expect(WireJSON.formatDate(date).hasSuffix(":16Z"))
        #expect(WireJSON.formatDate(Date(timeIntervalSince1970: 1_797_586_215.25)).hasSuffix(":15.250000Z"))
    }
}

extension CoreRequest {
    static func typedRequestRoundTrip(_ payload: Data) throws -> Data {
        try WireJSON.encoder().encode(try WireJSON.decoder().decode(Strict<Payload>.self, from: payload).value)
    }
    static func typedResponseRoundTrip(_ payload: Data) throws -> Data {
        try WireJSON.encoder().encode(try WireJSON.decoder().decode(Strict<Response>.self, from: payload).value)
    }
}

@Suite("Phase 2 typed payloads")
struct RuntimePayloadTests {
    /// Decoding into the typed Swift struct and encoding it again must reproduce the example
    /// exactly: this proves every field (nested ones included) exists on the Swift side.
    @Test("typed request payloads round-trip", arguments: CoreRequests.all.map { $0.type })
    func requestPayloads(type: String) throws {
        let kind = try #require(WireRegistry.requests[type])
        let payload = try payloadData(type)
        #expect(try normalized(kind.typedRequestRoundTrip(payload)) == normalized(payload))
    }

    @Test("typed response payloads round-trip", arguments: Array(Set(CoreRequests.all.map { $0.responseType })))
    func responsePayloads(type: String) throws {
        let kind = try #require(WireRegistry.responses[type])
        let payload = try payloadData(type)
        #expect(try normalized(kind.typedResponseRoundTrip(payload)) == normalized(payload))
    }

    @Test func chatDeltaEvent() throws {
        let env = try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("chat.delta"))
        guard case .event("chat.delta", let json) = env.body else { Issue.record("not an event"); return }
        let delta = try json.decode(ChatDeltaPayload.self)
        #expect(delta.index == 0 && delta.text == "Hi")
    }

    @Test func agentEventsDecode() throws {
        let step = try #require(AgentEvent(try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("agent.step"))))
        guard case .step(let payload) = step else { Issue.record("not a step"); return }
        #expect(payload.phase == .execute && payload.detail.tool == "current_time" && payload.detail.eventID == 1043)
        let task = try #require(AgentEvent(try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("agent.task"))))
        guard case .task(let record) = task else { Issue.record("not a task"); return }
        #expect(record.id == payload.taskID)
        #expect(AgentEvent(try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("chat.delta"))) == nil)
    }

    @Test func confirmApprovalFieldsDecodeAndEncode() throws {
        let data = try payloadData("approvals.list_result")
        let list = try WireJSON.decoder().decode(Strict<ApprovalsListResultPayload>.self, from: data).value
        let plain = try #require(list.approvals.first { !$0.confirm })
        #expect(plain.taskID == nil && plain.preview == nil)
        let agent = try #require(list.approvals.first { $0.confirm })
        #expect(agent.taskID != nil && agent.goal?.isEmpty == false && agent.preview?.hasPrefix("working_memory_set(") == true)
        let body = try ClientBody.request(CoreRequests.ApprovalDecide.self,
                                          ApprovalDecidePayload(approvalID: agent.id, allow: true, confirm: true))
        let object = try Repo.jsonObject(try WireJSON.encoder().encode(ClientEnvelope(body: body)))
        let payload = try #require(object["payload"] as? [String: Any])
        #expect(payload["confirm"] as? Bool == true && payload["scope"] as? String == "once")
    }

    @Test func dashboardFieldsDecode() throws {
        let data = try payloadData("dashboard.snapshot_result")
        let dash = try WireJSON.decoder().decode(Strict<DashboardSnapshotPayload>.self, from: data).value
        #expect(dash.model.state == .ready)
        #expect(dash.model.model?.engine == .llamaCpp)
        #expect(dash.model.estimate?.totalBytes == 13_304_544_896)
        #expect(dash.resources.hardCapBytes == 15_000_000_000)
        #expect(dash.tasks.first?.kind == .generation)
        #expect(dash.approvals.first?.capability == "file.read")
        #expect(dash.resources.governor?.level == .reduced)
    }

    @Test func governorStateDecodes() throws {
        let data = try payloadData("resources.snapshot_result")
        let snapshot = try WireJSON.decoder().decode(Strict<ResourcesSnapshotPayload>.self, from: data).value.snapshot
        let governor = try #require(snapshot.governor)
        #expect(governor.enabled && governor.level == .reduced && governor.sampledLevel == .reduced)
        #expect(governor.reasons == ["thermal=fair"])
        #expect(governor.lastTransition?.from == .nominal && governor.lastTransition?.to == .reduced)
        #expect(governor.pending == nil && governor.lastError == nil)
        #expect(governor.source == "native" && governor.helperPID == 48213)
        #expect(governor.signals?.thermalState == .fair && governor.signals?.powerSource == .ac)
        #expect(governor.policy.level == .reduced)
        #expect(governor.policy.inferenceDelayMs == 250 && governor.policy.schedulerMaxConcurrent == 2)
        #expect(governor.policy.contextBudgetFraction == 0.75 && governor.policy.backgroundConsolidation)
        #expect(snapshot.budgetBytes == 15_000_000_000)
        #expect(PressureLevel.nominal < .reduced && PressureLevel.constrained < .critical)
        // An older core sends no governor: still a valid snapshot.
        var object = try Repo.jsonObject(data)
        var inner = object["snapshot"] as! [String: Any]
        inner.removeValue(forKey: "governor")
        object["snapshot"] = inner
        let old = try WireJSON.decoder().decode(Strict<ResourcesSnapshotPayload>.self, from: try Repo.data(object)).value
        #expect(old.snapshot.governor == nil)
    }

    @Test func invalidPhase2PayloadIsRejected() throws {
        var object = try Repo.jsonObject(Repo.example("model.load"))
        var payload = object["payload"] as! [String: Any]
        payload["model"] = "oops"
        object["payload"] = payload
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ClientEnvelope.self, from: try Repo.data(object))
        }
        var reply = try Repo.jsonObject(Repo.example("chat.reply"))
        var replyPayload = reply["payload"] as! [String: Any]
        replyPayload.removeValue(forKey: "finish_reason")
        reply["payload"] = replyPayload
        #expect(throws: (any Error).self) {
            try WireJSON.decoder().decode(ServerEnvelope.self, from: try Repo.data(reply))
        }
    }

    @Test func typedRequestEncodesWireNames() throws {
        let body = try ClientBody.request(
            CoreRequests.ChatSend.self,
            ChatSendPayload(text: "hi", overrides: SamplingOverrides(temperature: 0.2, maxTokens: 64))
        )
        let object = try Repo.jsonObject(try WireJSON.encoder().encode(ClientEnvelope(body: body)))
        #expect(object["type"] as? String == "chat.send")
        let payload = try #require(object["payload"] as? [String: Any])
        let overrides = try #require(payload["overrides"] as? [String: Any])
        #expect(overrides["max_tokens"] as? Int == 64)
        #expect(payload["text"] as? String == "hi")
    }

    private func payloadData(_ type: String) throws -> Data {
        let object = try Repo.jsonObject(Repo.example(type))
        return try JSONSerialization.data(withJSONObject: object["payload"]!, options: [.sortedKeys])
    }
}

/// Canonical form for comparison: lowercase UUID-looking strings, drop JSON nulls.
private func normalized(_ data: Data) throws -> NSDictionary {
    func clean(_ value: Any) -> Any? {
        switch value {
        case is NSNull: return nil
        case let dict as [String: Any]: return dict.compactMapValues(clean)
        case let array as [Any]: return array.compactMap(clean)
        case let string as String where UUID(uuidString: string) != nil: return string.lowercased()
        default: return value
        }
    }
    return clean(try Repo.jsonObject(data)) as! NSDictionary
}

private func findEnum(in value: Any) -> [String]? {
    if let dict = value as? [String: Any] {
        if let values = dict["enum"] as? [String] { return values }
        for child in dict.values { if let found = findEnum(in: child) { return found } }
    } else if let array = value as? [Any] {
        for child in array { if let found = findEnum(in: child) { return found } }
    }
    return nil
}

@Suite("Phase 4 payloads")
struct Phase4PayloadTests {
    @Test func uiNotificationEventDecodes() throws {
        let env = try WireJSON.decoder().decode(ServerEnvelope.self, from: Repo.example("ui.notification"))
        guard case .event(CoreEvents.uiNotification, let json) = env.body else { Issue.record("not an event"); return }
        let note = try json.decode(UINotificationPayload.self).notification
        #expect(note.kind == .approvalRequired && note.confirm && note.showSystemNotification && note.seq == 17)
        #expect(note.expiresAt.timeIntervalSince(note.createdAt) == 600)
    }

    @Test func browserStatusDecodes() throws {
        let object = try Repo.jsonObject(Repo.example("browser.sessions_result"))
        let data = try JSONSerialization.data(withJSONObject: object["payload"]!, options: [.sortedKeys])
        let status = try WireJSON.decoder().decode(Strict<BrowserSessionsResultPayload>.self, from: data).value.status
        #expect(status.memory.countsTowardModelBudget == false && status.sessions.first?.state == BrowserSessionState.ready)
        #expect(ErrorCode(rawValue: "BROWSER_UNAVAILABLE") == .browserUnavailable)
    }
}
