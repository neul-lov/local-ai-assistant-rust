# Phase 7 report: Computer Control and Task Scheduler

Phase 7 is Rust-only, like Phases 5 and 6. No new crate was added. It adds a SQLite-backed task
scheduler, a fixed allowlist of macOS automation adapters (through `LAINativeHelper`), eight IPC
messages (`scheduler.*` ×5, `automation.*` ×3), their JSON Schemas and examples, agent tools, the
Scheduler and Automation settings screens, and the full management UI.

## Pieces

| Piece | Where | Role |
|---|---|---|
| Contracts | `lai-contracts` `components/scheduler.rs`, `components/automation.rs`, `ipc_payloads.rs`, `config.rs`, `errors.rs`, `tasks.rs` | Task/trigger/retry/run models, kind allowlist (`agent_goal`, `backup`, `reminder`) with strict argument models and JSON Schemas, `TaskScheduler` / `SchedulerStore` and `AutomationBackend` traits, `AutomationActionId` allowlist, `[automation]` config, error codes `AUTOMATION_UNAVAILABLE`, `USER_ACTIVE`, `PERMISSION_NOT_GRANTED`, `ACTION_NOT_ALLOWED`, `TaskKind::ScheduledTask` |
| Database | `lai-infra-db` `migrations/0007_scheduled_tasks.sql`, `migrations/0008_scheduler_agent_link.sql`, `scheduler_store.rs`, `agent_store.rs` | `scheduled_tasks` (kind `CHECK` allowlist, JSON columns validated, idempotency key `UNIQUE`) and `scheduled_task_runs` with **`UNIQUE (task_id, scheduled_for)`**; `claim_slot` runs in a `BEGIN IMMEDIATE` transaction; `agent_tasks.scheduler_run_id` links a scheduled run to its agent task atomically (partial `UNIQUE` index) |
| Scheduler service | `lai-application` `scheduler_service.rs`, `cron.rs` | due-run loop (≤60 s recompute), slot claims, retries with backoff, expiry, battery and concurrency settings, sleep/wake, startup recovery and `agent_goal` resume, notifications, audit; 5-field cron in an IANA time zone |
| Automation service | `lai-application` `automation_service.rs` | allowlist + strict arguments, user-activity gate (`USER_ACTIVE`), sleep gate (`SUSPENDED`), permission state, untrusted results, audit |
| Native helper host | `lai-infra-screen` `automation.rs` | `NativeAutomation`: its own `LAINativeHelper` process (started on use, stopped after 30 s idle) speaking `activity.idle_seconds` and `automation.*` |
| Agent tools | `lai-agent` `automation_tools.rs` | `list_apps`, `list_shortcuts` (read-only, untrusted), `open_app`, `create_note` (grantable `app.control` approval per app, preview), `run_shortcut` (confirm tier, fresh confirmed approval every time, no grant covers it) |
| Agent runner | `lai-agent` `scheduler_runner.rs` | `AgentSchedulerRunner`: `agent_goal` runs start an agent task (`actor = scheduler`) with `scheduler_run_id` written in the same INSERT as the task, write the id back to the run row (hook errors are logged explicitly), and resume the existing task after a crash (found by run id even when the run-row link is missing) |
| IPC handlers | `lai-agent` `phase7_handlers.rs` | `scheduler.list/create/update/cancel/runs`, `automation.status/adapters/request_permission` |
| Power wiring | `lai-agent` `runtime_handlers.rs` | `system.power(sleep)` suspends scheduler and automation; `wake` resumes both |
| Wiring | `lai-core` `app.rs`, `adapters.rs` | components `scheduler` and `automation` (after `ui_notifications`, before `ipc_server`), `settings_service` listener wakes the scheduler, `agent.recover()` then `scheduler.kick()`, macOS battery probe (`pmset -g batt`, cached 15 s) |
| Native helper | `apps/macos` `LAINativeHelperKit/Automation.swift`, `HelperServer.swift` | `activity.idle_seconds`, `automation.permissions`, `automation.request_permission`, `automation.list_apps`, `automation.list_shortcuts`, `automation.open_app`, `automation.create_note`, `automation.run_shortcut`; the `shortcuts` command drains stdout/stderr concurrently with bounded buffers and a timeout that terminates the child |
| App | `Phase7Protocol.swift`, `AppState+Phase7.swift`, `ScheduledAutomationViews.swift`, `SettingsView.swift`, `WireProtocol.swift`, `RuntimeProtocol.swift` | Swift models + requests, app state actions, Scheduled tab (create/edit/pause/resume/cancel/runs), Automation tab (permissions, idle gate, allowlist, shortcuts) |

## Computer Control: fixed, allowlisted adapters only

Exactly three actions exist (`AutomationActionId` is a closed enum):

| Action | What it does | Approval | Permission |
|---|---|---|---|
| `open_app` | Opens an installed app by bundle id with `activates = false` (never takes focus) | `app.control` grant for `app:<bundle_id>` (the user sees the bundle id) | — |
| `create_note` | Creates a note in Notes using **one fixed AppleScript template**; only the title and HTML body are substituted, escaped as string literals | `app.control` grant for `notes:create` (opening Notes does not cover it); preview shows title and body (bounded to 2,000 chars with an explicit omission marker) | Apple Events → Notes |
| `run_shortcut` | Runs one named Shortcut via `/usr/bin/shortcuts run <name>` (argv, no shell; input goes through a 0600 temp file). Both pipes are drained concurrently into 64 KiB-capped buffers (excess is read and dropped so the child never blocks) and the child is terminated (SIGTERM, then SIGKILL) after a 55 s timeout (15 s for `shortcuts list`), before the core's request timeout | **confirm tier**: `confirm = true` on a fresh approval every run; `GrantScope::Once` only; no grant or session approval covers it | — |

* **No arbitrary AppleScript / shell / JavaScript.** Unknown argument keys (e.g. a `script` field)
  are rejected with `ACTION_NOT_ALLOWED` by `parse_action_arguments` before any helper call; there
  is no tool or IPC that accepts a script. `run_shortcut` names are checked (1–128 chars, no
  control characters, not starting with `-`) and must exist in the user's library.
* **No synthetic input.** Nothing in the core or helper creates or posts a `CGEvent`. The helper
  only *reads* how long the user has been idle (`CGEventSource.secondsSinceLastEventType`) and
  lists installed apps / shortcuts.
* **Not implemented from the roadmap:** `reveal_in_finder` was listed as optional in the roadmap
  and is not in the requested allowlist (`open_app`, `create_note`, `run_shortcut`), so it does not
  exist.

### User-activity pause (`USER_ACTIVE`)

* Every action starts with `wait_until_idle`: it polls `activity.idle_seconds` (period
  `[automation] idle_poll_millis`, default 250 ms). While the user's last input is more recent
  than `user_pause_seconds` (default 2.0 s), automation pauses (`paused_for_user`, `paused_until =
  now + remaining`) and waits.
* If the user stays active for `max_wait_for_idle_seconds` (default 20.0 s), the action fails
  with `USER_ACTIVE` (`retryable = true`, details `reason = user_active`, `idle_seconds`); the
  helper is never called for the action and the agent tool reports `USER_ACTIVE`.
* When the user stops (idle ≥ pause) the pause clears and the action proceeds. `automation.status`
  reports `user_active`, `idle_seconds`, `paused_for_user`.
* `system.power(sleep)` closes the gate: a waiting action is interrupted at once with `SUSPENDED`
  and new actions are refused until `wake`.
* `agent.tool_timeout_seconds` default was raised from 20 s to 30 s so an agent tool call can wait
  through the default 20 s idle wait. The automation tools cap themselves at 30 s; `run_shortcut`
  in the helper may take up to 60 s at the helper RPC level, still bounded by the task timeout.
* The helper timer that stops an idle helper is generation-guarded (same pattern as the Keychain
  host): an idle timer armed by an earlier call cannot stop a helper that is serving a new call.

### Approvals

Approval gates reuse the Phase 1–6 permission service: `open_app` and `create_note` ask for an
`app.control` grant whose resource is `app:<bundle id>` (a session or persistent grant covers
later calls for that app only; another app asks again). `run_shortcut` is `irreversible = true`
and `confirm = true`; the permission service only allows it with `confirm = true` and
`GrantScope::Once`, and leaves no grant. Automation results are marked `untrusted: true`, so a
task that used them is tainted and further side-effect tools need approval as usual. Scheduled
agent tasks run with actor `scheduler`; any side-effect tool still needs an approval, which
cannot be granted by a scheduled task on its own.

## Task Scheduler

### Schema (`0007_scheduled_tasks.sql`)

* `scheduled_tasks`: `id`, `name`, `kind CHECK IN ('agent_goal','backup','reminder')`,
  `trigger_json`, `arguments_json`, `retry_json` (`json_valid`), `max_runtime_seconds`, `priority`
  (1–5), `enabled`, `paused`, `expires_at`, `next_run_at`, `last_run_at`, `status`
  (`scheduled/running/succeeded/failed/cancelled/paused/interrupted/skipped`), `attempts`,
  `last_error`, `run_count`, `idempotency_key UNIQUE`, `created_at`, `updated_at`.
* `scheduled_task_runs`: `id`, `task_id → scheduled_tasks ON DELETE CASCADE`, `scheduled_for`,
  `attempt` (1–5), `status` (`running/succeeded/failed/skipped/interrupted/cancelled`),
  `started_at`, `finished_at`, `error`, `result_json`, `agent_task_id`,
  **`UNIQUE (task_id, scheduled_for)`**.
* `0008_scheduler_agent_link.sql`: `agent_tasks.scheduler_run_id` (nullable, written in the same
  `INSERT` that creates the agent task) with a partial `UNIQUE` index, so at most one agent task
  exists per scheduled run. The column is internal recovery state and is not part of the IPC
  `AgentTaskRecord` JSON (the wire format is unchanged).

### Slot-claim algorithm (`SqliteSchedulerStore::claim_slot`)

Inside one `BEGIN IMMEDIATE` transaction:

1. The task must exist, be enabled, not paused and not cancelled, otherwise `None`.
2. If the task has a `failed`/`interrupted` run with `attempt < max_attempts`, that **same row**
   is retried (`attempt + 1`, `status = running`, `started_at = now`, `error = NULL`). Retries
   always reuse the slot row, never create a second one.
3. Otherwise the slot row is inserted with `INSERT … ON CONFLICT (task_id, scheduled_for) DO
   NOTHING`. If the slot already has a row (running, succeeded, cancelled, skipped, or out of
   attempts) the claim returns `None` — a second caller does nothing.
4. On success the task becomes `running`, `last_run_at = now`, `attempts = attempt`,
   `next_run_at = NULL`.

Because the row is claimed before anything runs, a second process, a restart or a sleep/wake
cycle can never execute the same slot twice; the tests race eight claimers over two SQLite
connections on the same file and exactly one wins. Without attempts left, a failed slot is final.

### Triggers, kinds, lifecycle

* Triggers (exactly one): `run_at` (one-shot, must be in the future), `interval_seconds` (fixed
  cadence from each slot), or a standard 5-field `cron` (`*`, lists, ranges, steps, month/weekday
  names, day-of-week `0`/`7` = Sunday; DOM and DOW use the usual OR rule when both are
  restricted) interpreted in `timezone` (IANA, default `Asia/Seoul`). The next occurrence is
  computed over calendar days/hours/minutes with DST gaps skipped and ambiguous times resolved to
  the earliest valid instant. Missed recurring slots are not replayed: the next time is the first
  occurrence after *now*.
* Kinds: `agent_goal {goal, session_id?, allowed_tools?, max_steps?}`, `backup {}`, `reminder
  {title, body?}`. Unknown kinds and unknown argument keys are `VALIDATION_FAILED`; the kind
  allowlist is enforced in contracts, the DB `CHECK`, and at runtime.
* Lifecycle (`scheduler.update`): rename, trigger, arguments, priority, pause/resume
  (`paused`/`enabled`, must agree when both are sent), expiry (omitted keep / timestamp set /
  `null` clear / `clear_expires_at: true` clear — the explicit flag is what the Swift app sends
  when the `Expires` toggle is turned off, since a `nil` optional is omitted from its JSON),
  retry policy, runtime limit. `scheduler.cancel` (idempotent) marks the task
  cancelled, clears `next_run_at`, and cancels a run in progress. Creating a second task with the
  same `idempotency_key` is `CONFLICT` with the existing `task_id`.
* Execution: each run is tracked in the task registry (`TaskKind::scheduled_task`) with a real
  cancel callback (`TrackOptions::cancel` sending on the run's watch signal), so it appears in
  the dashboard as cancellable and cancelling it there stops the run (`max_runtime_seconds` is
  enforced by a timeout too).
  Failure retries per `RetryPolicy` (`max_attempts` 1–5, `backoff_seconds` 0–86400);
  final failure notifies the app ("Scheduled task failed", level `error`, honouring
  `ui.show_notifications`) and is audited (`scheduler.failed` with `will_retry`).
* Expiry: once `now >= expires_at` the task is cancelled with `last_error = "expired"` and audit
  `scheduler.cancel {reason: expired}` instead of running.
* Settings: `scheduler.enabled` (off = loop does nothing, state kept), `scheduler.max_concurrent_tasks`
  (1–4, checked before each run starts), `scheduler.run_on_battery` (off + on battery: a recurring
  slot is recorded `skipped` with `error = "battery"` and the task moves on; a one-shot task is
  held until on power or its `expires_at`). The switch listener wakes the loop immediately.
* Sleep/wake: `system.power(sleep)` suspends the loop; `wake` resumes and runs at most one missed
  slot per task.
* Startup recovery: `app.start()` runs `agent.recover()` first, then `scheduler.kick()`. Recovery
  marks every `running` run `interrupted`; a retryable one is scheduled again on the same slot row
  after its backoff (an `agent_goal` row that has an `agent_task_id` is resumed through
  `agent.resume`, never started from scratch), one without attempts left is failed and finalized.
  For an `agent_goal` run whose `agent_task_id` is still NULL (the core died after creating the
  agent task, which persisted `scheduler_run_id` in the same INSERT, but before writing the id
  back to the run row), recovery looks up the existing agent task by `scheduler_run_id`, writes
  the link back (logging any failure explicitly — no `let _ =`) and resumes it instead of
  spawning a duplicate.
* Audit: `scheduler.create`, `scheduler.update`, `scheduler.cancel`, `scheduler.run`,
  `scheduler.failed`, `scheduler.recover`; argument bodies (goal text, reminder body) are not in
  the audit log.

## IPC, schemas, settings, UI

* `scheduler.list` (Empty → `scheduler.list_result`), `scheduler.create` (TaskSpec →
  `scheduler.task`), `scheduler.update` (TaskUpdate → `scheduler.task`), `scheduler.cancel`
  (`task_id` → `scheduler.task`), `scheduler.runs` (`task_id?`, `limit` → `scheduler.runs_result`).
* `automation.status` (Empty → `automation.status_result`), `automation.adapters` (Empty →
  `automation.adapters_result`), `automation.request_permission` (`target` →
  `automation.permission_result`).
* `schemas/ipc/v1`: `client_message.schema.json` and `server_message.schema.json` gained the 8
  request + 6 response definitions and data definitions (TaskSpec, TaskTrigger, RetryPolicy,
  TaskUpdate — including `clear_expires_at` — ScheduledTask, TaskRun, TaskKindInfo,
  AutomationAdapter, AutomationStatus, …);
  `error_codes.schema.json` gained the four new codes; `TaskKind` gained `scheduled_task`;
  14 new examples: 128 examples over 131 files, `export-schemas --check` passes.
* Settings: all three `scheduler.*` settings are wired (loop reads them live through the settings
  listener). `[automation]` in `config.toml` holds `user_pause_seconds`, `max_wait_for_idle_seconds`
  and `idle_poll_millis` (shown in the Automation tab's footer).
* SwiftUI Scheduled tab: the three settings plus a real task list (status, kind, trigger summary,
  next/last run, run count, last error), New task / Edit sheet (kind-specific forms, once /
  interval / cron trigger, time zone, expiry, priority, retry, runtime limit, idempotency key;
  warnings for agent goals and shortcuts), Pause/Resume, Cancel with confirmation, and a run
  history sheet (slot, attempt, status, duration, error, result summary). The old "arrives in a
  later phase" footer was removed.
* SwiftUI Automation tab: helper state, allowed action count, user activity / paused indicator,
  macOS permission rows with Request buttons (`accessibility`, `com.apple.Notes`), the three
  allowlisted adapters with descriptions and required permissions, read-only shortcuts list and
  the number of apps available for `open_app`.

## Verification

Run on Linux (sandbox), Rust toolchain via `zig cc` linker, Swift toolchain unavailable:

* `cargo test --workspace --no-fail-fast -- --test-threads=1`: **603 passed, 13 failed, 3
  ignored**. All 13 failures are the pre-existing Linux sandbox environment failures — 4 in
  `lai-core --test e2e_model_runtime` (sparse model files of 15 GB fail with `FileTooLarge`,
  errno 27) and 9 in `lai-infra-browser --test host_worker` (Chromium not installed, `ENOENT`).
  Every Phase 7 test passes:
  * `lai-contracts` unit tests: automation allowlist/arguments (4), scheduler triggers/kinds/update
    (4, including `clear_expires_at` parsing/validation and `null`-vs-omitted expiry)
  * `lai-application` unit tests: cron parser and next-occurrence (6)
  * `lai-infra-db` unit tests (`scheduler_store`, 7): unique slot claims, retries on the same row,
    success final, recovery interrupts, idempotency key and skipped slots, run link persisted and
    NotFound on a missing run, DB allowlist
  * `lai-infra-db` `stores` agent tests: `agent_task_is_linked_to_a_scheduled_run_once`
    (atomic `scheduler_run_id`, lookup by run id, partial `UNIQUE` duplicate refusal, not in IPC
    JSON)
  * `lai-application --test test_scheduler` (16): validation, update/pause/resume/cancel,
    **slot-claim uniqueness across 8 concurrent claimers on 2 connections**, due reminder +
    notification, `scheduler.enabled` off, expiry, battery skip/hold, retry then success, final
    failure notification + audit, max concurrency 1, **sleep holds runs / wake never duplicates**,
    **restart recovery resumes the agent task on the same row**, recovery with no attempts left,
    **restart recovery with `agent_task_id` NULL finds and resumes the agent task by
    `scheduler_run_id` (no duplicate)**, **dashboard cancel (`TaskRegistry` reports
    `cancellable: true` and cancels the run)**, **`update` clears `expires_at` (`clear_expires_at`
    and explicit null)**
  * `lai-application --test test_automation` (6): strict allowlist before any call, **`USER_ACTIVE`
    pause and recovery**, waiting until the user stops, **sleep cancels a wait with `SUSPENDED`**,
    permission error remapping and `AUTOMATION_UNAVAILABLE`, status/permissions
  * `lai-agent --test test_automation_tools` (7): read-only untrusted lists, `open_app` grant per
    app (deny → nothing runs; session grant covers repeats; another app asks again), `create_note`
    preview and Notes grant, **`run_shortcut` confirm tier every time with no grant left behind**,
    `USER_ACTIVE` as a tool error with nothing run, strict arguments / unknown tool / backend
    errors, tainted task still asks
  * `lai-infra-screen --test subprocess_helper` automation module (3): real fake helper protocol
    (`idle_seconds`, permissions, request_permission, lists, all three actions, exact arguments,
    `NotFound`/`PermissionDenied`/`AutomationUnavailable`, idle stop and restart)
  * `lai-agent --test test_agent_core`: includes the two scheduler-runner regression tests —
    **`scheduler_run_id` persisted with the task even when the link hook fails**, and **the
    existing agent task is found by run id and resumed after a restart (no duplicate)**
  * `lai-core --test e2e_phase7_recovery` (1): real core restart on the same SQLite database — a
    scheduled `agent_goal` run whose `agent_task_id` was never written back finds the existing
    interrupted agent task by `scheduler_run_id`, links it, resumes it (`resume_count >= 1`) and
    leaves exactly one agent task and one run row
  * `lai-core --test e2e_phase7` (1): real core socket + real helper process: 8 IPCs, 3 adapters,
    `user_active` from idle, permission request and invalid target, scheduler create validation
    and idempotency `CONFLICT`, pause/resume, reminder runs once and notifies, **sleep holds a due
    run and wake runs it exactly once**, cancel, runs list, audit without reminder body, helper
    saw only allowlist ops
* `cargo clippy --workspace --all-targets`: exit 0, **0 errors** (warnings are the workspace-wide
  pre-existing `result_large_err` and style lints; new code adds no new lint category).
* `cargo run -p lai-core -- export-schemas --check`: `ok: 131 files match, 128 examples validate`.

### Swift not compiled here — items to verify with `swift test` on macOS

* `apps/macos/Sources/LAINativeHelperKit/Automation.swift` (new) and the new `HelperServer` ops:
  Carbon `AECreateDesc`/`AEDeterminePermissionToAutomateTarget` bridging, `NSWorkspace`
  `openApplication(at:configuration:)` concurrency annotations under Swift 6, `NSAppleScript`
  fixed template + error-number mapping, `/usr/bin/shortcuts` stdin temp file, and the helper
  idle/restart behaviour. Re-verify the reworked `runShortcutsCommand`: readable pipe handlers
  under Swift 6 strict concurrency, concurrent bounded drain of large stdout+stderr (no
  deadlock, memory capped at 64 KiB per stream), and the 55 s / 15 s timeout terminating the
  child (SIGTERM → SIGKILL) and reporting `timeout`.
* `apps/macos/Sources/LAICoreClient/Phase7Protocol.swift` fix for clearing expiry: `TaskUpdate`
  gained `clearExpiresAt` (`clear_expires_at`); `WireProtocolTests` decodes the updated
  `scheduler.update` example, and `ScheduledAutomationViews.swift` sends
  `clearExpiresAt: true` when the `Expires` toggle is turned off on a task that had an expiry.
* `apps/macos/Sources/LAICoreClient/Phase7Protocol.swift` (new), `RuntimeProtocol.swift`
  (`CoreRequests.all` + `TaskKind.scheduledTask`), `WireProtocol.swift` (4 new `ErrorCode` cases):
  `WireProtocolTests` automatically checks all 14 new examples decode and round-trip typed
  payloads, and the error-code schema set matches.
* `apps/macos/Sources/LAIAssistantKit/AppState+Phase7.swift` (new) + `AppState.swift` fields and
  `refreshAll()` additions; `Phase7EndToEndTests.swift` (new, live core).
* `apps/macos/Sources/LocalAIAssistant/ScheduledAutomationViews.swift` (new) and `SettingsView.swift`
  (Scheduled tab now full management, new Automation tab): compile the SwiftUI views and render
  them in both appearances (existing `ViewRenderingTests` renders `SettingsView`).
* Real-device checks: Notes Apple Events prompt and note creation; `accessibility` prompt reading
  idle seconds; `open_app` not activating; `run_shortcut` confirm preview; `USER_ACTIVE` while
  typing; battery skip with `pmset`.

## Review fixes (branch `phase7-review-fixes`)

A review of the merged Phase 7 found four problems; this branch fixes them.

1. **Notes template escaping (AppleScript).** `escapeAppleScript` compared Swift `Character`s, so a
   quote or backslash followed by a combining mark or a zero-width joiner (one `Character`) was not
   escaped, while AppleScript still reads a bare quote and would end the literal. Escaping now works
   on Unicode scalars; line/paragraph separators become `\n`; C0/C1 controls and bidi controls are
   dropped. `escapeHTML` works on scalars too. Swift tests (`AutomationEscapeTests`) check attack
   strings against a literal reader, the template, and the real AppleScript parser (`return "…"`).
2. **Shortcut time limit.** The tool call (30 s by default, including up to 20 s of waiting for the
   user to pause) could time out while the helper let the Shortcut run for 55 s, so the agent saw a
   timeout while the Shortcut kept going. The tool now passes its own deadline
   (`ToolContext::deadline`); `AutomationService::execute_within` starts the Shortcut only with at
   least 5 s left and gives the helper what is left minus a 4 s margin (at most 55 s). The helper
   receives `timeout_seconds`, stops the Shortcut at that limit (SIGTERM, 1 s, SIGKILL) and answers
   `timeout` ("it may have done part of its work"); the core waits 3 s past the limit for that answer,
   which is still inside the tool call. Too little time left is `TIMEOUT` with
   `reason = shortcut_not_started` and nothing runs.
3. **Approval previews.** `create_note` and `run_shortcut` previews were cut at 2,000 characters while
   a note body can be 10,000 and Shortcut input 4,000. They now use the registry's preview limit
   (24,000), so the whole schema-allowed title, body and input is always shown.
4. **Scheduled agent goals on a clean quit.** The scheduler's stop sent its cancel signal and the runner
   waited with `cancel_on_exit = true`, and the core interrupted agent tasks before the scheduler
   stopped, so a quit either cancelled the agent task or recorded the run as failed. Now waiting never
   cancels (`wait(…, false)`); a cancelled run or one over `max_runtime_seconds` cancels its agent task
   explicitly (`AgentGoalRunner::cancel_goal`); `CoreApplication::stop` stops the scheduler before
   `agent.shutdown()`, and the scheduler's stop aborts without cancelling. The run row stays `running`,
   the agent task becomes `interrupted`, and the next start resumes it on the same row.

Tests: `cargo test --workspace` 622 passed, 0 failed, 3 ignored (616 before). New: preview limits,
shortcut budget (service and tool), helper `timeout_seconds` (fake helper), scheduler stop does not
cancel / runtime limit and dashboard cancel do, runner wait never cancels and `cancel_goal` does.
The Swift changes are not compiled here (no Swift toolchain).
