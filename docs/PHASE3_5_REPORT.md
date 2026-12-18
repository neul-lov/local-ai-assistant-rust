# Phase 3.5 report: Phase 3 UI, detached agent tasks, approval confirm tier

Phase 3.5 builds on Phase 3 (cc211d3) and the follow-up commits up to 9f176e3. The layer rules did not change:
contracts import nothing; application and infrastructure import only contracts; bootstrap wires everything.

## Core

### Agent task lifetime is independent of requests

| Before | Now |
|---|---|
| `agent.run` / `agent.resume` held the IPC request open until the task ended, so a long task hit the request timeout. A timeout or client disconnect cancelled the task. | `agent.run` / `agent.resume` validate the request, create the task and reply at once with **`agent.started`** (status `queued`). The task runs in the core. |
| Steps went only to the requesting connection. | `agent.step` (typed `AgentStepDetail`) and the new **`agent.task`** (status changes and the final record) are **broadcast to every authenticated UI**, tagged with the id of the request that started the task. |
| — | **`agent.cancel`** is the only way to stop a task. Closing a window, a request timing out or a UI disconnecting does not stop it. |
| — | Core shutdown cancels running tasks and leaves them **`interrupted`**, so they can be resumed. |
| `memory.clear` and `memory.delete` could erase data while a task was still writing to it. | Erasing all memory, a session or a task **cancels the matching running tasks first**. |

`AgentStepDetail` is a strict model with these fields: `thought`, `action`, `tool`, `arguments`, `error_code`,
`error`, `event_id`, `untrusted`, `continues` and `reason`. Each phase fills only the fields that apply to it.

### Approvals

* **What the request shows.** `PermissionRequest` and `PendingApproval` now carry `task_id`, `goal` and `preview`.
  * The goal is the user's own words, neutralized and truncated to 500 characters.
  * The preview is the exact call, `tool({...args})`, neutralized and truncated to 2000 characters.
* **Confirm tier.** A tool registered as `irreversible` always asks for approval, even when the task is not tainted.
  * Such an approval is marked `confirm: true`.
  * Allowing it requires `approvals.decide` with `confirm: true` and scope `once`. Anything else is a protocol
    error.
  * Grants never cover it, so each call asks again.
  * None of the current built-in tools is irreversible. The tier exists for future tools.
* **Timeouts.** The approval timeout setting is back to 10–3600 s, default 120 s. The IPC request maximum is now
  600 s.
  * A permission request made inside an IPC request waits at most the request's remaining time (minus 5 s).
  * Agent tasks are not request-bound, so they can wait the full setting.

### New chat IPC

* `chat.sessions` → `chat.sessions_result` lists conversations: title, last update, message count.
* `chat.rename_session` → `chat.session` renames a conversation. The title is trimmed, and an empty title clears it.

### Review fixes

| Item | Fix |
|---|---|
| `retrieval_max_items = 0` still recalled memories | Recall returns nothing when the limit is 0 or less. The final list is capped at the limit; it used to be limit plus extras. |
| `memory.clear` left agent tasks running | It cancels all running tasks before erasing. `memory.delete` of a session or task cancels the matching ones. |
| The archive export leaked sensitive events | Without `include_sensitive`, an archive event is written as `[redacted]` when its content is classified sensitive or when it is a source of a sensitive memory. The export pages through the whole store. |
| `max_steps = 0` was accepted | `max_steps` must be 1–100 (or omitted for the default), otherwise `PROTOCOL_ERROR`. |
| `safe_eval` overflow | Non-finite floats and integers above 10^30 are rejected at every constant and operation. Deep nesting is a tool failure instead of a `RecursionError`. |
| `working_memory_get` limit | It pages through up to 1000 notes of the task and returns the newest 50. It used to read only the first 100 across all tasks. |
| Flaky agent test (`json_valid(output)` CHECK failure) | `parse_decision` rejects `NaN` and `Infinity` and float literals that overflow to `inf`, plus lone surrogates. A tiny model could produce these, and they reached SQLite as invalid JSON. |
| `memory.delete` with an upper-case UUID found nothing (found by the new Swift test) | The core canonicalizes UUID targets. The app also sends them lower case. |
| `chat.rename_session` with a blank title stored `""` | A blank title clears it (`null`). |
| `swift test` sometimes hung forever while stopping a core (Phase 2 `CoreLauncher.terminate`) | `Process.waitUntilExit()` could block on the main thread after the child was already reaped. Shutdown now polls the process and the kernel (`kill(pid, 0)`) with bounded waits. |

## macOS app

* **Agent Tasks window** (header button, or `WindowManager.showAgents`):
  * goal, tool picker (irreversible and side-effect tools are labeled), max steps, and "use this chat";
  * task list with status badges;
  * live typed steps: phase, tool, arguments, thought, errors and untrusted markers;
  * stored steps for tasks that ran while the window was closed;
  * the answer and the error;
  * **Cancel** for active tasks and **Resume** for interrupted ones.
* **Long-term Memory window:**
  * search with kind, inactive and sensitive filters;
  * a detail view with provenance (sources and excerpts) and version history;
  * **edit** (content, value, importance), **confirm it's true** (verify) and **retract** with a reason;
  * **delete** behind a confirmation dialog that says it cannot be undone;
  * **remember** a new fact;
  * **export**, with an "include sensitive" toggle and "Show in Finder".
* **Chat header:**
  * a conversation menu to switch conversations and rename the current one;
  * a **context gauge** with used and limit tokens, the level color and a per-part breakdown tooltip, plus a
    **Consolidate** button;
  * buttons for the Agent and Memory windows.
* **Approvals card:**
  * shows the task, goal and call preview;
  * for `confirm` approvals it shows a warning and an "I understand this cannot be undone" checkbox, and only
    Deny / Allow once;
  * the session and persistent buttons are hidden.
* **Event stream.** `CoreClient` routes events that no request is waiting for to `onBroadcastEvent`.
  `CoreConnection.agentEvents()` turns them into an ordered stream that `AppState` applies. Each task keeps at
  most 200 steps in memory.

## Tests

| Check | Result |
|---|---|
| `pytest` (core) | 269 passed, 1 skipped (real 9B model, opt-in). `tests/integration/test_phase35_core.py` adds 10 tests: detached start, shutdown → interrupted → resume, `max_steps=0`, the confirm tier, the approval wait cap, the 10–3600 s range, calculator limits, working memory paging, cancel on erasure, redacted export. |
| `mypy --strict src tests` | No issues in 121 files. |
| Schema export | Re-exporting gives no diff. New examples: `agent.started`, `agent.task`, `chat.sessions`, `chat.sessions_result`, `chat.rename_session`. Every example round-trips through the Swift models. |
| `swift test` | 54 tests passed (37 protocol/client, 17 app-level against the real core and tiny engines). New: agent event decoding, confirm-approval encoding, a detached agent task streamed to **two** UIs, sessions/rename/context gauge, memory browser actions (remember → edit v2 → retract → export → delete), and rendering of the new views and windows. |

### Known limits

* With the tiny random test model an agent task usually ends `failed` (`INVALID_DECISION`). The UI tests accept
  either outcome; the real-model run is opt-in (`LAI_REAL_MODEL=1`).
* No built-in tool is irreversible yet, so the confirm UI is exercised with a constructed approval. The core
  path is tested with a test-only irreversible tool.
