import Foundation
import Testing
@testable import LAIAssistantKit
import LAICoreClient

// Phase 7 through the app layer against the real core: the scheduler's full lifecycle
// (`scheduler.create/list/update/cancel/runs`), a reminder that runs on time, the automation
// allowlist and status (`automation.adapters/status/request_permission`). The helper process
// itself and the approval gates are covered against the Rust core and a scripted helper in
// `lai-core/tests/e2e_phase7.rs`, `lai-agent/tests/test_automation_tools.rs` and
// `lai-application/tests/test_scheduler.rs`.

@Suite("Phase 7 scheduler and automation against a live core", .serialized, .enabled(if: Repo.coreAvailable, "lai-core or the engines .venv not built"))
@MainActor
struct Phase7EndToEndTests {
    @Test func schedulerLifecycleAndAutomationAllowlist() async throws {
        try await withHarness { h in
            let state = try await h.connectedApp()

            // ---- scheduler.list: no tasks yet, the three allowlisted kinds
            await state.refreshScheduler()
            #expect(state.schedulerTasks.isEmpty)
            #expect(state.schedulerKinds.map(\.id) == ["agent_goal", "backup", "reminder"])

            // ---- automation.adapters: exactly the three allowlisted actions
            await state.refreshAutomationAdapters()
            #expect(state.automationAdapters.map(\.id) == [.openApp, .createNote, .runShortcut])
            #expect(state.automationAdapters.allSatisfy { $0.sideEffect })
            #expect(state.automationAdapters.first { $0.id == .createNote }?.requiresPermission == "com.apple.Notes")

            // ---- automation.status reports the helper state (available or not on this machine)
            await state.refreshAutomation()
            let status = try #require(state.automationStatus)
            #expect(status.adapterCount == 3)
            #expect(status.pausedForUser == false || status.userActive)

            // ---- automation.request_permission refuses a bad target
            let bad = await state.requestAutomationPermission("bad target; rm -rf ~")
            #expect(bad == nil)
            #expect(state.lastError != nil)
            state.clearError()

            // ---- scheduler.create: a reminder that runs in under a second. A one-shot task waits
            // while the Mac is on battery unless scheduler.run_on_battery is on, so turn it on:
            // otherwise this test fails on an unplugged laptop. (The power gate itself is covered
            // in lai-application/tests/test_scheduler.rs.)
            #expect(await state.updateSettings(["scheduler.run_on_battery": .bool(true)]))
            var reminderArgs: [String: JSONValue] = [:]
            reminderArgs["title"] = .string("스위프트 알림")
            reminderArgs["body"] = .string("앱 계층에서 만든 작업")
            let spec = TaskSpec(
                name: "테스트 알림", kind: "reminder",
                trigger: .once(Date().addingTimeInterval(0.8)),
                arguments: reminderArgs
            )
            let reminder = try #require(await state.createScheduledTask(spec))
            #expect(reminder.status == .scheduled)
            #expect(state.schedulerTasks.contains { $0.id == reminder.id })

            try await waitFor("the reminder ran", timeout: 30) {
                await state.refreshScheduler()
                return state.schedulerTasks.first { $0.id == reminder.id }?.status == .succeeded
            }
            let done = try #require(state.schedulerTasks.first { $0.id == reminder.id })
            #expect(done.runCount == 1)
            #expect(done.nextRunAt == nil)
            let runs = await state.fetchSchedulerRuns(taskID: reminder.id, limit: 10)
            #expect(runs.count == 1)
            #expect(runs.first?.status == .succeeded)
            if case .object(let result)? = runs.first?.result {
                #expect(result["notified"]?.boolValue == true)
            } else {
                Issue.record("the run result is not an object")
            }

            // ---- scheduler.create: a repeating backup, pause, resume, cancel
            let backup = try #require(await state.createScheduledTask(TaskSpec(
                name: "앱 백업", kind: "backup", trigger: .interval(3600), arguments: [:]
            )))
            #expect(backup.status == .scheduled)
            #expect(backup.spec.retry.maxAttempts == 3)
            let paused = try #require(await state.setScheduledTaskPaused(backup, paused: true))
            #expect(paused.paused && paused.status == .paused && !paused.spec.enabled)
            let resumed = try #require(await state.setScheduledTaskPaused(paused, paused: false))
            #expect(!resumed.paused && resumed.status == .scheduled)
            let cancelled = try #require(await state.cancelScheduledTask(backup.id))
            #expect(cancelled.status == .cancelled)
            #expect(cancelled.nextRunAt == nil)

            // ---- a duplicate idempotency key and an invalid kind are refused by the core
            let keyed = TaskSpec(
                name: "한 번만", kind: "reminder",
                trigger: .once(Date().addingTimeInterval(3600)),
                arguments: ["title": .string("x")], idempotencyKey: "swift-once"
            )
            #expect(await state.createScheduledTask(keyed) != nil)
            #expect(await state.createScheduledTask(keyed) == nil)
            #expect(state.lastError != nil)
            state.clearError()
            #expect(await state.createScheduledTask(TaskSpec(
                name: "bad", kind: "shell", trigger: .interval(60), arguments: ["command": .string("id")]
            )) == nil)
            #expect(state.lastError != nil)
            state.clearError()
        }
    }
}

@Suite("Phase 7 wire shapes")
struct Phase7WireTests {
    @Test func taskSpecEncodesSnakeCaseDefaults() throws {
        let body = try ClientBody.request(
            Phase7Requests.SchedulerCreate.self,
            TaskSpec(name: "백업", kind: "backup", trigger: .cron("0 7 * * *"))
        )
        let object = try JSONSerialization.jsonObject(
            with: WireJSON.encoder().encode(ClientEnvelope(body: body))
        ) as! [String: Any]
        #expect(object["type"] as? String == "scheduler.create")
        let payload = try #require(object["payload"] as? [String: Any])
        #expect(payload["max_runtime_seconds"] as? Int == 600)
        #expect(payload["priority"] as? Int == 3)
        #expect(payload["enabled"] as? Bool == true)
        #expect(payload["idempotency_key"] == nil)
        let trigger = try #require(payload["trigger"] as? [String: Any])
        #expect(trigger["cron"] as? String == "0 7 * * *")
        #expect(trigger["timezone"] as? String == "Asia/Seoul")
        let retry = try #require(payload["retry"] as? [String: Any])
        #expect(retry["max_attempts"] as? Int == 3 && retry["backoff_seconds"] as? Int == 60)
    }

    @Test func taskUpdateEncodesOnlyChangedFields() throws {
        let id = UUID()
        let body = try ClientBody.request(
            Phase7Requests.SchedulerUpdate.self, TaskUpdate(taskID: id, paused: true)
        )
        let object = try JSONSerialization.jsonObject(
            with: WireJSON.encoder().encode(ClientEnvelope(body: body))
        ) as! [String: Any]
        let payload = try #require(object["payload"] as? [String: Any])
        #expect(Set(payload.keys) == ["task_id", "paused"])
        #expect(payload["paused"] as? Bool == true)
        #expect(payload["task_id"] as? String == id.uuidString.lowercased())
    }

    @Test func phase7ErrorCodesAreKnown() {
        let cases: [(String, ErrorCode)] = [
            ("AUTOMATION_UNAVAILABLE", .automationUnavailable), ("USER_ACTIVE", .userActive),
            ("PERMISSION_NOT_GRANTED", .permissionNotGranted), ("ACTION_NOT_ALLOWED", .actionNotAllowed),
        ]
        for (raw, code) in cases {
            #expect(ErrorCode(rawValue: raw) == code)
            #expect(code.rawValue == raw)
        }
    }
}
