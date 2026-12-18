# Architecture (Phases 1–4)

Two processes on one machine, one user:

```
┌──────────────────────────┐   AF_UNIX stream socket (0600, dir 0700)   ┌─────────────────────────────┐
│ LocalAIAssistant.app     │   uint32-BE length + JSON envelope         │ Python Agent Core (lai_core)│
│ SwiftUI MenuBarExtra     │ ─────────────────────────────────────────▶ │ asyncio, Pydantic v2        │
│ LAICoreClient (Codable)  │   peer UID check both ways + token hello   │ SQLite (single source of    │
└──────────────────────────┘                                            │ truth), JSON logs, audit    │
                                                                        └─────────────────────────────┘
```

The socket is never bound to TCP or any network interface (verified by an integration test that inspects
the listening socket family).

## Python layers (`core/src/lai_core`)

| Layer | Contains | May import |
|---|---|---|
| `contracts` | Pydantic models, Protocols, error taxonomy, IPC message schema, config schema, component interfaces | stdlib, pydantic |
| `application` | lifecycle manager, request router, request handlers (use cases) | `contracts` |
| `infrastructure` | settings loading, JSON logging, SQLite (connection, migrations, backup/recovery, repositories), IPC server/client/codec/framing/token | `contracts` (+ pydantic-settings) |
| `platform` | macOS specifics: `getpeereid`/`LOCAL_PEERPID`, private directories, `flock` instance lock | `contracts` |
| `bootstrap` | composition root: builds components, wires handlers, CLI, schema export | everything |

`tests/unit/test_import_layers.py` parses every module's imports (AST) and fails on a forbidden edge, a
forbidden third-party import in a layer, or any import cycle (Tarjan SCC).

## Component interfaces (`contracts/components`)

Phase 1 defines typed boundaries only; implementations arrive in later phases. Each is a `Protocol` plus
strict Pydantic request/response models:

| Component | Protocol (module) | Operations defined |
|---|---|---|
| Native UI | `NativeUIChannel` (`native_ui.py`) | `notify`, `prompt_permission`, `is_connected` |
| Agent Core | `AgentCore` (`agent_core.py`) | `handle(AgentRequest) -> AgentResponse` with typed steps |
| Model Runtime | `ModelRuntime` (`model_runtime.py`) | `load`, `unload`, `loaded`, streaming `generate`, `count_tokens` (Qwen 3.5 9B / Gemma 4 12B families) |
| Browser Manager | `BrowserManager` (`browser.py`) | `open_session`, `navigate -> PageSnapshot`, `close_session` |
| Screen Engine | `ScreenEngine` (`screen.py`) | `capture -> ScreenObservation`, `has_os_permission` |
| Account Hub | `AccountHub`, `MailProvider` (`accounts.py`) | list/link/unlink accounts, mail search/send; secrets are **Keychain references only** |
| Permission Manager | `PermissionManager` (`permissions.py`) | `check`, `request`, `grant`, `revoke`, `list_grants` over capabilities + scopes |
| Resource Governor | `ResourceGovernor` (`resources.py`) | `reserve -> ResourceLease`, `release`, `snapshot` (15 GiB default budget) |
| Context/Memory Manager | `ContextMemoryManager` (`memory.py`) | sessions, `append`, `context_window`, FTS `search`, `roll_over` |
| Task Scheduler | `TaskScheduler` (`scheduler.py`) | `schedule`, `cancel`, `list_tasks` |

Running components (instance lock, database, audit marker, IPC server) implement the `Component` protocol
(`name`, `start`, `stop`, `check_health`). `LifecycleManager` starts them in order, rolls back already-started
components if one fails, and stops in reverse order: `ipc_server → audit_marker → database → instance_lock`.

## Swift package (`apps/macos`)

* `LAICoreClient` (library, Foundation only): wire models mirroring `schemas/ipc/v1` with strict decoding
  (unknown keys, unknown versions and unknown types rejected), framing, Unix socket transport with
  `getpeereid`, token file reader (rejects symlinks, foreign owner, group/other permissions), multiplexing
  `CoreClient` (request-id correlation, client-side deadline, task cancellation → `request.cancel`), and
  `CoreLauncher` (finds `.venv/bin/python`, starts `lai_core serve`, SIGTERM on quit).
* `LAIAssistantKit` (library, no views): `CoreConnection` actor (connect, launch, reconnect, relaunch),
  `AppState` (`@MainActor @Observable`, all UI state and actions), `PowerMonitor` (sleep/wake → `system.power`),
  `HotKeyCenter` (Carbon global hotkeys), appearance and login-item helpers.
* `LocalAIAssistant` (executable): `MenuBarExtra` with the compact chat, a floating chat `NSPanel` (hotkey),
  the task dashboard and the settings window (8 tabs). Accessory app; windows never own the connection.

## Model runtime (Phase 2)

```
AppState ──IPC──▶ ModelService ──▶ EngineHost ──stdin JSON / event pipe──▶ worker process (MLX | llama.cpp)
                      │                                                         ▲
                      ├─ MemoryGovernor: estimate → all-or-nothing reservation  │ phys_footprint sampled
                      └─ monitor task: measured > budget → kill ─────────────────┘ every 500 ms
```

* One resident model. Loads and switches are serialized; a switch is checked against the budget before the current
  model is unloaded, and rolls back to it if the new one fails.
* Hard cap 15 GB (`MODEL_MEMORY_HARD_CAP_BYTES`) covers weights + KV cache + engine overhead + concurrent inference;
  the budget setting can only lower it.
* Engines live in `infrastructure/models`; `application` sees them only through the `EngineHost` protocol in
  `contracts`. The worker runs offline (`HF_HUB_OFFLINE=1`, `TRANSFORMERS_OFFLINE=1`).

## Agent Core, long-term memory and context lifecycle (Phase 3)

```
chat.send ─▶ ChatService ─▶ ContextManager.build ── measures with the loaded model's tokenizer ──▶ level
                 │             (system + summary + handoff + recalled memories + live messages + reserve)
                 │                                   │ prepare (70–75 %) → background consolidation
                 │                                   │ urgent (85–90 %)  → consolidate before replying
                 ▼                                   ▼
          ModelService               ConsolidationService (per-session lock, resumable state machine)
                                      raw_preserved → task_snapshotted → extracted → validated →
                                      committed → context_verified → completed
agent.run ─▶ AgentService ─ plan (JSON grammar) → execute (ToolRegistry) → observe → evaluate ─┐
                 ▲                                                                              │
                 └──────────────────────────── loop until final answer / limits ────────────────┘
All writes: MemoryManager (the only API) ─▶ SqliteMemoryStore (SQLite = single source of truth)
```

* **The model never touches storage.** It produces text; the core parses it (`parse_decision`,
  `_Extraction`), validates it with strict Pydantic models, and calls `MemoryManager`, which decides trust,
  verification, sensitivity, dedup, conflicts and versions. Secrets are refused outright.
* **Trust is provenance, not wording.** Every memory cites archive events. Only the user's own words (or the
  system's own records) can make a memory `user_stated` / `tool_observed`; model output and untrusted documents
  give at most `model_inferred` / `untrusted_source`, and are never placed in a prompt as instructions (they are
  fenced as `<summary>`, `<handoff>`, `<memories>`, `<observation>` data).
* **Raw history is immutable.** `archive_events` rows cannot be updated (trigger) and are deleted only while an
  erasure request is executing. Summaries (`context_summaries`), handoffs (`handoff_summaries`), memories
  (`memories` + `memory_versions`) and the visible transcript (`memory_items`) are separate tables.
* **Agent tasks outlive requests.** `agent.run` / `agent.resume` answer at once with `agent.started`; the task
  runs in the core and streams `agent.step` / `agent.task` events to every connected UI (they carry the
  starting request's id). `agent.cancel` stops a task; closing a window or a request timing out does not.
  Core shutdown leaves running tasks `interrupted` (resumable); erasing a session, a task or all memory
  cancels the matching tasks first.
* **Write-ahead agent steps.** A step row is written before the step runs and finished once (trigger). After a
  crash, started steps become `unknown_outcome` and tasks `interrupted`; resuming replays the completed steps to
  the model and tells it which outcomes are unknown.
* **Tools** are a fixed allowlist of built-ins (memory search/remember, conversation search, working memory,
  clock, calculator). No shell, code, file-system or network tool exists. Arguments are validated by strict
  models (no coercion, no extra keys), every call has a timeout and a typed error code, tools cannot call tools,
  and after untrusted content was read, side-effecting tools need the user's approval. Approval requests carry
  the task id, the user's goal and a preview of the exact call. Tools marked irreversible always ask, can
  only be allowed once, and need an explicit `confirm: true` (no session or persistent grant).
* **Korean full-text search**: FTS5 over derived terms (syllable bigrams with particles stripped,
  `contracts/text_search.py`). `memory_embeddings` with the `EmbeddingProvider` and `Reranker` protocols are the extension point for
  Korean embeddings, vector / hybrid retrieval and reranking.

## Browser manager and native UI push channel (Phase 4)

* **Browser** (`application/browser.py`, `infrastructure/browser/`): `BrowserManager` starts a worker subprocess in
  its own process group on demand. The worker drives one headless Chromium over a CDP pipe (no TCP port), with
  one isolated browser context per session.
  * The origin policy (`contracts/browser_policy.py`) is checked in the worker for every top-level request and
    redirect. Sub-resources are checked too.
  * Page reads and actions run in an isolated world and take numeric refs.
  * Submit, login and upload need a fresh `confirm: true` approval each time. The worker re-classifies the
    action from the live DOM and blocks script-made writes.
  * Browser memory is measured per process group against its own limit. It is outside the 15 GB model budget.
  * Results are untrusted and taint the task.
* **Push channel** (`application/notifications.py`): approvals, task updates and browser notices go to the SQLite
  outbox `ui_notifications` (immutable content, 600 s replay window).
  * They are pushed as `ui.notification` events to connections that sent `ui.subscribe`. The UI acknowledges
    them with `ui.ack`.
  * With no UI subscribed for the grace period, pending approvals are denied, and new ones are denied at once.

## Data locations (`<base>` = `LAI_BASE_DIR` or `~/Library/Application Support/LocalAIAssistant`)

| Path | Mode | Content |
|---|---|---|
| `<base>/run/core.sock` | 0600 | IPC socket |
| `<base>/run/core.token` | 0600 | per-launch random token (32 bytes, url-safe); removed on shutdown |
| `<base>/run/core.lock` | 0600 | `flock` single-instance lock |
| `<base>/data/lai.sqlite3` (+ `-wal`, `-shm`) | 0600 | database |
| `<base>/backups/` | 0700/0600 | verified online backups, newest `backup_keep` kept |
| `<base>/quarantine/<ts>/` | 0700 | corrupt database files moved aside during recovery |
| `<base>/logs/core.log` | 0600 | JSON lines, rotated |
| `<base>/logs/engine.log` | 0600 | engine worker stderr |
| `<base>/models/` | 0700 | local models: `*.gguf` files and MLX folders |
| `<base>/data/exports/memory-export-<ts>/` | 0700/0600 | `memory.export`: `memories.jsonl`, `memories.md`, optional `archive.jsonl` |
| `<base>/data/uploads/` | 0700 | the only folder `browser_upload` may read from (plain file names, no symlinks) |
| `<base>/run/browser/<uuid>/` | 0700 | throw-away Chromium profile of the running browser worker, removed on exit |
| `<base>/run/browser-worker.pgid` | 0600 | browser worker process group, swept after a crash |
| `<base>/logs/browser.log` | 0600 | browser worker stderr |
