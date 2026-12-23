# Architecture (Phases 1–9)

One user on one machine: the SwiftUI app talks to the Rust core over a Unix socket, and the core
starts short-lived Swift helper subprocesses only when needed (`LAINativeHelper` for screen capture
and Keychain access, plus the browser worker and the Python engine worker):

```
┌──────────────────────────┐   AF_UNIX stream socket (0600, dir 0700)   ┌─────────────────────────────┐
│ LocalAIAssistant.app     │   uint32-BE length + JSON envelope         │ Rust Agent Core (lai-core)  │
│ SwiftUI in AppKit windows│ ─────────────────────────────────────────▶ │ tokio, serde                │
│ LAICoreClient (Codable)  │   peer UID check both ways + token hello   │ SQLite (single source of    │
└──────────────────────────┘                                            │ truth), JSON logs, audit    │
                                                                        └─────────────────────────────┘
```

The socket is never bound to TCP or any network interface (verified by an integration test that inspects
the listening socket family).

## Rust layers (`core/crates`)

| Layer | Crate(s) | Contains | May depend on |
|---|---|---|---|
| `contracts` | `lai-contracts` | serde models, traits, error taxonomy, IPC message schema, config schema, component interfaces | no workspace crate |
| `application` | `lai-application`, `lai-agent` | lifecycle manager, request router, request handlers (use cases); agent, tools, browser manager, screen service, account service and phase 3–6 handlers | `lai-contracts` (`lai-agent` also `lai-application`) |
| `infrastructure` | `lai-infrastructure`, `lai-infra-ipc`, `lai-infra-db`, `lai-infra-models`, `lai-infra-browser`, `lai-infra-screen`, `lai-infra-accounts`, `lai-infra-cloud` | settings loading, JSON logging, SQLite (connection, migrations, backup/recovery, repositories), IPC server/client/codec/framing/token, engine host, browser worker, native helper host (`lai-infra-screen`: screen helper process and Keychain helper client), Google OAuth / Gmail / Calendar REST and loopback redirect (`lai-infra-accounts`), OpenAI-compatible cloud chat models (`lai-infra-cloud`) | `lai-contracts` (see [core/CONVENTIONS.md](../core/CONVENTIONS.md)) |
| `platform` | `lai-platform` | macOS specifics: `getpeereid`/`LOCAL_PEERPID`, private directories, `flock` instance lock | `lai-contracts` |
| `bootstrap` | `lai-core` (binary) | composition root: builds components, wires handlers, CLI, schema export | everything |

The layer edges are the crates' Cargo dependencies, so a forbidden edge or a cycle does not compile.

## Component interfaces (`lai-contracts`, `components/`)

Phase 1 defines typed boundaries only; implementations arrive in later phases. Each is a trait plus
strict serde request/response models:

| Component | Trait (module) | Operations defined |
|---|---|---|
| Native UI | `NativeUIChannel` (`native_ui.rs`) | `notify`, `prompt_permission`, `is_connected` |
| Agent Core | `AgentCore` (`agent_core.rs`) | `handle(AgentRequest) -> AgentResponse` with typed steps |
| Model Runtime | `ModelRuntime` (`model_runtime.rs`) | `load`, `unload`, `loaded`, streaming `generate`, `count_tokens` (Qwen 3.5 9B / Gemma 4 12B families) |
| Browser Manager | `BrowserManager` (`browser.rs`) | `open_session`, `navigate -> PageSnapshot`, `close_session` |
| Screen Engine | `ScreenEngine` (`screen.rs`) | `capture -> ScreenObservation`, `has_os_permission` |
| Account Hub | `AccountHub`, `MailProvider` (`accounts.rs`) | list/link/unlink accounts, mail search/send; secrets are **Keychain references only** |
| Permission Manager | `PermissionManager` (`permissions.rs`) | `check`, `request`, `grant`, `revoke`, `list_grants` over capabilities + scopes |
| Resource Governor | `ResourceGovernor` (`resources.rs`) | `reserve -> ResourceLease`, `release`, `snapshot` (15 GiB default budget) |
| Context/Memory Manager | `ContextMemoryManager` (`memory.rs`) | sessions, `append`, `context_window`, FTS `search`, `roll_over` |
| Task Scheduler | `TaskScheduler` (`scheduler.rs`) | `schedule`, `cancel`, `list_tasks` |

Running components (instance lock, database, audit marker, IPC server, model runtime, browser manager,
screen engine, account hub, Keychain helper, notifications) implement the `Component` trait
(`name`, `start`, `stop`, `check_health`). `LifecycleManager` starts them in order, rolls back already-started
components if one fails, and stops in reverse order: `ipc_server → notifications → accounts → keychain → screen →
browser → model_service → settings_service → audit_marker → database → instance_lock`.

## Swift package (`apps/macos`)

* `LAICoreClient` (library, Foundation only): wire models mirroring `schemas/ipc/v1` with strict decoding
  (unknown keys, unknown versions and unknown types rejected), framing, Unix socket transport with
  `getpeereid`, token file reader (rejects symlinks, foreign owner, group/other permissions), multiplexing
  `CoreClient` (request-id correlation, client-side deadline, task cancellation → `request.cancel`), and
  `CoreLauncher` (finds `core/target/{release,debug}/lai-core` or `$LAI_CORE_BINARY`, starts `lai-core serve`,
  SIGTERM on quit).
* `LAIAssistantKit` (library, no views): `CoreConnection` actor (connect, launch, reconnect, relaunch),
  `AppState` (`@MainActor @Observable`, all UI state and actions), `PowerMonitor` (sleep/wake → `system.power`),
  `HotKeyCenter` (Carbon global hotkeys), appearance and login-item helpers.
* `LocalAIAssistant` (executable): a menu bar icon that toggles the chat `NSPanel` (also on the hotkey; it stays open
  while other windows are used, and account sign-ins run inside the chat),
  the task dashboard and the settings window (8 tabs). Accessory app; windows never own the connection.

## Model runtime (Phase 2)

```
AppState ──IPC──▶ ModelService ──▶ EngineHost ──stdin JSON / event pipe──▶ worker process (MLX | llama.cpp)
                      │                                                         ▲
                      ├─ MemoryGovernor: estimate → all-or-nothing reservation  │ phys_footprint sampled
                      └─ monitor task: measured > budget → kill ─────────────────┘ every 500 ms
```

* Two slots (`ModelSlot`): a tiny router model and a large worker, both loaded on demand and unloaded when idle
  (see Hybrid model routing). In each slot loads and switches are serialized; a switch is checked against the budget before the current
  model is unloaded, and rolls back to it if the new one fails.
* Hard cap 15 GB (`MODEL_MEMORY_HARD_CAP_BYTES`) covers weights + KV cache + engine overhead + concurrent inference;
  the budget setting can only lower it.
* Engines run in the Python worker `lai_engines` (`core/engines`), hosted by `lai-infra-models`; `application`
  sees them only through the `EngineHost` trait in `lai-contracts`. The worker runs offline (`HF_HUB_OFFLINE=1`, `TRANSFORMERS_OFFLINE=1`).
* Engine-specific options (`EngineOptions`) are settings read on every load and checked twice (setting ranges in the
  core, the same ranges again in the worker; unknown keys are refused). Only the loaded engine's part is sent with `load`:
  * llama.cpp (`inference.llama_cpp.*`): `gpu_layers` (-1 = all), `batch_size`, `threads` (0 = automatic),
    `flash_attention`, `use_mmap`, `min_p`, `repeat_penalty`, `seed` (-1 = random).
  * MLX (`inference.mlx.*`): `cache_limit_mb` (never more than 1/8 of the memory limit), `min_p`, `repetition_penalty`,
    `seed`. With a seed the sampler is re-seeded before each reply, so the same prompt gives the same reply.
  * They apply on the next load. The memory estimate and the 15 GB cap do not depend on them.

## Hybrid model routing

```
chat, agent, consolidation ─▶ HybridRouter ─ private? ─ yes ─▶ worker slot (large local model)
   (each call: RouteHint)          │                              ▲
                                   ├─ small talk ─▶ router slot   │ offline, 429, 5xx, timeout, broken stream:
                                   └─ else ───────▶ cloud model ──┘ same messages, answer continued
```

* `RouteHint` defaults to private: a caller has to say that a call may leave this Mac.
* Fixed rules (`privacy.rs`) decide what is private. The tiny model's JSON classification can only add to
  them, and the finished prompt is checked again right before a cloud call.
* `local_only` on conversations, agent tasks and memories is one-way and carried along by database triggers.
* API keys are in the Keychain only (`cloud_account.rs`).
* Details, limits and what is unverified: [ROUTING_REPORT.md](ROUTING_REPORT.md).

## Agent Core, long-term memory and context lifecycle (Phase 3)

```
chat.send ─▶ ChatService ─▶ ContextManager.build ── measures with the loaded model's tokenizer (else an estimate) ──▶ level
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
  `Extraction`), validates it with strict serde models, and calls `MemoryManager`, which decides trust,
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
  clock, calculator, opening the sign-in box). No shell, code, file-system or network tool exists. Arguments are validated by strict
  models (no coercion, no extra keys), every call has a timeout and a typed error code, tools cannot call tools,
  and after untrusted content was read, side-effecting tools need the user's approval. Approval requests carry
  the task id, the user's goal and a preview of the exact call. Tools marked irreversible always ask, can
  only be allowed once, and need an explicit `confirm: true` (no session or persistent grant).
* **Korean full-text search**: FTS5 over derived terms (syllable bigrams with particles stripped,
  `lai-contracts` `text_search.rs`). `memory_embeddings` with the `EmbeddingProvider` and `Reranker` protocols are the extension point for
  Korean embeddings, vector / hybrid retrieval and reranking.

## Browser manager and native UI push channel (Phase 4)

* **Browser** (`lai-agent` `browser.rs`, `lai-infra-browser`): `BrowserManager` starts a worker subprocess in
  its own process group on demand. The worker (`lai-core browser-worker`) drives one headless Chromium over a CDP pipe (no TCP port), with
  one isolated browser context per session.
  * The origin policy (`lai-contracts` `browser_policy.rs`) is checked in the worker for every top-level request and
    redirect. Sub-resources are checked too.
  * Page reads and actions run in an isolated world and take numeric refs.
  * Submit, login and upload need a fresh `confirm: true` approval each time. The worker re-classifies the
    action from the live DOM and blocks script-made writes.
  * Browser memory is measured per process group against its own limit. It is outside the 15 GB model budget.
  * A plain page open (`navigate`, a GET) that failed with a transient Chromium network error (connection reset,
    timed out, network changed, ...) or the worker's own timeout is sent again up to `browser.navigation_retries`
    times (default 2, pauses 0.5 s, 1 s, 2 s, at most 4 s). The origin policy is checked again before each attempt.
    Clicks, form submits, typing, uploads and history steps are never retried. A worker that stopped answering is not
    retried either.
  * **Downloads** (`lai-infra-browser` `downloads.rs`): off unless `browser.downloads_enabled` (default on) and the
    core gives the worker the isolated folder `<data>/downloads` (created 0700, a symlink is refused). Chromium saves
    each download by GUID in the session's staging folder inside the throw-away profile (`allowAndName`), so a page
    never chooses a path. Only downloads started from a session's page, from an origin the policy allows, are kept.
    On completion the worker copies the file into the folder with `O_EXCL | O_NOFOLLOW`, mode 0600 (never
    executable), a safe name (last path component, no control or path characters, no leading dot, at most 120
    characters, ` (n)` for duplicates) and, on macOS, `com.apple.quarantine`. Over `browser.download_max_mb`, over
    `browser.download_timeout_seconds`, cancelled (`browser_downloads` with `cancel`, or the session closing) or
    interrupted: no file is kept and the staging file is removed. Finished downloads are audited
    (`browser.download`: name, size, origin). Nothing ever opens or runs a downloaded file.
  * Results are untrusted and taint the task.
* **Push channel** (`lai-application` `notifications.rs`): approvals, task updates and browser notices go to the SQLite
  outbox `ui_notifications` (immutable content, 600 s replay window).
  * They are pushed as `ui.notification` events to connections that sent `ui.subscribe`. The UI acknowledges
    them with `ui.ack`.
  * With no UI subscribed for the grace period, pending approvals are denied, and new ones are denied at once.

## Screen Engine (Phase 5, Rust only)

* **Helper** (`apps/macos` `LAINativeHelper`, `lai-infra-screen`): one Swift subprocess with ScreenCaptureKit,
  Vision OCR and Accessibility, in its own process group, JSON lines over stdin/stdout. Started lazily and only
  while `screen.capture_enabled` is on; stopped (and its group killed) when capture is turned off or the core
  stops; it exits by itself when stdin closes.
* **Service** (`lai-application` `screen_service.rs`): the frontmost app is checked against
  `screen.excluded_apps` before any pixel is read, excluded apps' windows are filtered out of the frame, password
  fields are blacked out, unchanged frames (difference hash within 4 bits, or identical text) are skipped before
  OCR. Text stays in memory (`screen.retention_hours`, 0 = discard after use); audit events carry no text.
* **Agents** (`lai-agent` `screen_tools.rs`): the `screen_read` tool reuses the engine (no capture of its own). It
  fails at once while `screen.capture_enabled` is off, and needs a `screen.capture` grant for resource `screen`
  (once, session or always, as the user picks). It returns the latest fresh capture or takes one (`refresh`), as
  untrusted data (the task is tainted). It is *memory-only*: the model sees the text, but the agent stores
  `[not stored: N characters ...]` in its steps and the archive, so screen text is still never written to disk;
  a resumed task reads the screen again. The capture is marked used (retention 0 discards it).
* **Prompt** (`context_manager.rs`): the newest fresh capture is an untrusted `<screen trust="untrusted">`
  section at the end of the system prompt, at most 5 % of the context limit (`breakdown.screen`).
* **IPC**: `screen.status`, `screen.capture_now`, `screen.clear_history`, `screen.request_permission`.
  See [PHASE5_REPORT.md](PHASE5_REPORT.md).

## Account Hub (Phase 6, Rust only)

* **OAuth** (`lai-infra-accounts`): Google OAuth 2.0 with PKCE (S256) and a `127.0.0.1` loopback redirect.
* **Tokens**: the refresh token only in the macOS Keychain, written and read by `LAINativeHelper`
  (`keychain_*` operations, services under `com.localaiassistant.accounts.` only, a separate helper process
  started on use and stopped when idle); the access token only in the core's memory. The `accounts` table, IPC
  payloads, logs and audit hold no token.
* **Service** (`lai-application` `account_service.rs`): link, refresh (before expiry, once after 401,
  `invalid_grant` → `needs_relink`), unlink (revoke, Keychain, row, cache, grants).
* **Tools** (`lai-agent` `account_tools.rs`): reads need an approval per account and return untrusted data;
  `gmail_send` and `calendar_create_event` are confirm-tier (fresh `confirm=true` approval each time) and are
  refused while `accounts.read_only` is on.
* **IPC**: `accounts.list`, `accounts.begin_link`, `accounts.complete_link`, `accounts.unlink`, `accounts.refresh`.
  See [PHASE6_REPORT.md](PHASE6_REPORT.md).

## Computer Control and Task Scheduler (Phase 7, Rust only)

* **Allowlisted automation** (`lai-application` `automation_service.rs`, `lai-infra-screen` `automation.rs`):
  only `open_app`, `create_note` (one fixed AppleScript template, escaped arguments) and `run_shortcut`
  (`/usr/bin/shortcuts`, argv + temp-file stdin). No arbitrary AppleScript, shell or synthetic input;
  the helper only reads `activity.idle_seconds` (`CGEventSource.secondsSinceLastEventType`). Every action
  waits until the user has been idle for `[automation] user_pause_seconds` and fails with `USER_ACTIVE`
  when they stay active for `max_wait_for_idle_seconds`; `system.power(sleep)` pauses it (`SUSPENDED`).
  Agent tools (`lai-agent` `automation_tools.rs`): `open_app`/`create_note` need an `app.control` grant
  per app, `run_shortcut` needs a fresh confirmed approval every time, and results are untrusted.
* **Scheduler** (`lai-infra-db` `migrations/0007_scheduled_tasks.sql`, `scheduler_store.rs`;
  `lai-application` `scheduler_service.rs`, `cron.rs`): `scheduled_tasks` + `scheduled_task_runs` with
  `UNIQUE (task_id, scheduled_for)`; a slot is claimed inside `BEGIN IMMEDIATE` before anything runs, so
  restarts, sleep/wake and racing callers never duplicate a run. Kinds `agent_goal` (agent task, resumed
  after a crash), `backup`, `reminder`; triggers once / interval / 5-field cron in an IANA time zone;
  retries with backoff, expiry, `scheduler.enabled` / `max_concurrent_tasks` / `run_on_battery`,
  startup recovery and audit.
* **IPC**: `scheduler.list`, `scheduler.create`, `scheduler.update`, `scheduler.cancel`, `scheduler.runs`,
  `automation.status`, `automation.adapters`, `automation.request_permission`.
  See [PHASE7_REPORT.md](PHASE7_REPORT.md).

## Resource Governor (Phase 8, Rust only)

* **Sampling** (`lai-infra-screen` `pressure.rs`, `apps/macos` `LAINativeHelperKit/SystemPressure.swift`):
  `NativePressure` asks its own on-demand `LAINativeHelper` process for `system.pressure` (memory pressure
  level, available memory, load per core, `ProcessInfo.thermalState`, IOKit power source and battery, Low
  Power Mode) every `[governor] sample_interval_ms` (5 s; every sixth time while the Mac is calm and
  the assistant does nothing). `source = "recorded"` replays a JSON-lines trace
  (`RecordedPressureSource`) instead; `"none"` samples nothing.
* **Levels** (`lai-contracts` `components/governor.rs`): `classify` maps a sample to NOMINAL / REDUCED /
  CONSTRAINED / CRITICAL (the worst signal wins); `Hysteresis` escalates after 3 consecutive samples above
  the level and de-escalates after 5 below it. `POLICY_TABLE` gives each level's limits.
* **Consumers** (`lai-application` `governor.rs`, wired in `lai-core` `app.rs`): the scheduler, Screen
  Engine, browser manager, context manager and chat consolidation read their settings through
  `SystemGovernor::govern` (values can only go down); `ModelService` paces generations (delay, shorter
  replies, and a pause between generation steps, below); level listeners kick the scheduler, re-arm the screen loop and shed idle browser sessions. The
  model memory budget (15 GB hard cap) is never governed. `resources.adaptive_throttling` off: NOMINAL,
  no sampling, no helper. State in `resources.snapshot` / `dashboard.snapshot` (`governor`).
* **Inference pacing between steps** (`token_pause_ms`: 0 / 15 / 60 / 200 ms by level, at most 1 s): the engine
  worker waits this long after each streamed token before asking the engine for the next one. Both engines
  generate lazily (Python generators), so the wait suspends the engine itself: llama.cpp does no work at all while
  waiting; MLX finishes the one step it already queued (`mx.async_eval` pipelining) and then the GPU is idle. The
  KV cache and sampler state stay in the suspended generator, so nothing is recomputed. A cancel ends a pause at
  once. A level change reaches generations that are already running (`EngineHost::set_pace`, worker op `pace`).
  Tokens are streamed as they are made; the chat sends them to the app at most every 40 ms, together. `scripts/bench_throttling.py` measures tokens per second,
  worker CPU time and CPU utilization per pause (fake engine on any machine, real models on the Mac).
* **GPU** (`apps/macos` `LAINativeHelperKit/GPUActivity.swift`): macOS has no supported GPU utilization API. The
  helper reads what the IOKit registry exposes with public IOKit calls: `IOAccelerator` `PerformanceStatistics`
  (`Device Utilization %`, `In use system memory`) and the accelerator's per-process user clients (`AppUsage`
  `accumulatedGPUTime`). The core sends the assistant's own process ids (`exclude_pids`), and the helper reports
  other apps' GPU share between two samples (`gpu_other_utilization`). Fallbacks, never a guess: without the
  per-process data the device total counts as other apps' use only while the assistant runs no inference itself;
  without any data there is no GPU signal (`null`). Other apps' GPU use ≥ 50 % → REDUCED, ≥ 85 % → CONSTRAINED, so
  the assistant's inference pauses longer between steps and yields the GPU. These registry keys are not a
  documented contract and may change with macOS; check them on each macOS release.
  See [PHASE8_REPORT.md](PHASE8_REPORT.md).

## Korean embeddings and hybrid retrieval (Phase 8.5, Rust only)

* **Models** (`lai-infra-models` `embeddings.rs`): GGUF embedding models live in `<base>/models/embeddings/`
  (never listed as chat models: the chat scan skips that folder and any GGUF with a pooling type or an
  encoder architecture). `memory.embedding_model_id` (default `qwen3-embedding-0.6b`) matches a file stem
  or its prefix, case-insensitive.
* **Worker** (`engines/src/lai_engines` `LlamaCppEmbedder`, `lai-infra-models` `host.rs`): its own engine
  process, `load` with `"mode": "embedding"` and the `embed` op (llama.cpp embedding mode, the model's
  pooling, L2-normalised on the Rust side). Qwen3-Embedding queries get its retrieval instruction.
* **Evictable lease** (`lai-application` `memory.rs`, `embedding.rs`): the worker reserves weights + KV +
  compute + overhead with `ModelMemoryGovernor::reserve_evictable`. A chat/generation model's `reserve`
  evicts it (kills the process, releases the lease) only when that makes the reservation fit; the worker's
  own reservation never evicts anything and is refused when the budget is taken. Its measured RSS is added
  to `measured_model_bytes`; the monitor evicts it if the measured total passes the budget, unloads it when
  idle at CRITICAL pressure or after 5 idle minutes. The 15 GB cap is unchanged.
* **Writes and search** (`memory_manager.rs`): a memory write embeds the content when the worker can run
  (a failure leaves the memory saved, without a vector); search fuses FTS5 and cosine ranks with RRF and
  silently stays FTS-only when no vector path is available.
* **Reindex** (`embedding_reindex.rs`, table `embedding_reindex_jobs`, migration 0009): a batch job embeds
  searchable memories without an up-to-date vector (content SHA-256, model and dimension must match),
  persists its cursor after each batch, resumes after a restart, can be cancelled, pauses while a chat
  generation runs, at CONSTRAINED/CRITICAL pressure or while the chat model holds the budget, and purges
  other models' vectors when the model changes. IPC: `memory.embeddings_status`,
  `memory.reindex_embeddings`. See [PHASE8_5_REPORT.md](PHASE8_5_REPORT.md).

## Process model, launch modes and hardening (Phase 9, Rust only)

```
packaged mode                                          development mode
launchd ──(LaunchAgent com.localaiassistant.core)──▶   LocalAIAssistant (swift run / Xcode)
   │ RunAtLoad, KeepAlive{SuccessfulExit=false}            │ CoreLauncher: lai-core serve, SIGTERM on quit
   ▼                                                       ▼
lai-core serve ─┬─▶ engine worker (python -m lai_engines.worker, one per loaded model / embedder)
                ├─▶ LAINativeHelper (screen, Keychain, automation, pressure; on demand)
                └─▶ browser worker (Chromium, CDP pipe; while sessions exist)
LocalAIAssistant.app ──IPC (Unix socket + token)──▶ lai-core     (the app never owns the core in packaged mode)
```

* **Launch modes.** `CoreLaunchMode.detect()` picks `.launchAgent` for an `.app` that ships
  `Contents/MacOS/lai-core` and `Contents/Library/LaunchAgents/com.localaiassistant.core.plist`, else
  `.appManaged`; `LAI_LAUNCH_MODE` overrides. In packaged mode the app registers the agent with
  `SMAppService.agent(plistName:)` and only connects; launchd restarts a crashed core and a clean stop
  (exit 0) stays stopped. The core finds the shipped engines in `Contents/Resources/engines`
  (`find_bundle_engines`) and the helper next to itself.
* **Nothing outlives the core.** Every subprocess is a child of `lai-core`: the engine worker exits when
  its stdin closes (also after `SIGKILL` of the core), the helper and the browser worker are stopped
  with their component, and a crashed browser's process group is swept at the next start. Verified by
  `e2e_integration.rs` (clean stop: no subprocess, socket, token or SQLite handle left) and
  `e2e_hardening.rs` (`SIGKILL` mid-task: no orphan, restart marks the task `interrupted`).
* **Leak audits.** `lai-core/tests/soak.rs` (model switches, chats, agent tasks, screen on/off,
  schedules; descriptors and subprocesses per round), `lai-agent` `repeated_task_sessions_…` (browser
  contexts and workers), `core/engines/tests/test_leaks.py` (tracemalloc, threads, cancel tokens) and the
  Swift `Phase9LifecycleTests` (retain cycles of `AppState` / `CoreConnection`). `scripts/verify.sh
  --soak` runs them with many rounds.
* **Recovery.** A corrupt database is quarantined and the newest valid backup restored at start; the core
  then records `storage.recovered` in the (restored) audit log, so the recovery is never silent.
* **Trust boundaries.** IPC: owner-only socket directory and token file, peer UID check, a token per core
  start. Tool output is untrusted data; a side effect after it, and every irreversible action
  (`run_shortcut`), waits for the user's confirmation of that exact call (`e2e_injection.rs`). Secrets are
  refused by long-term memory and never reach the audit trail or the logs; OAuth tokens live only in
  the Keychain.
* **Reference.** `docs/REFERENCE.md` (generated by `scripts/gen_reference.py`) lists every IPC message and
  every table; `scripts/verify.sh` runs all checks; `.github/workflows` run them on Linux for every push
  and on macOS by hand or for a `v*` tag.

## Website sign-ins, effort and app language (Rust only)

**Website sign-ins** (`logins.*`, `lai-agent/src/logins.rs`). A Chromium window
(`lai-core browser-login-worker`) signs in, one at a time, in an off-the-record browser context. With a
saved user name and password it stays minimized and presses the site's own buttons
(`sign_in_page.js`); without them it is shown and the user signs in there.

- What only the user can do comes back as a `step`, shown by the app: a code to type, a number to tap
  on the phone, a request to approve, or a choice between the page's own buttons. `logins.answer`
  returns it. This is a fixed program, not the language model: the AI sees neither the page nor the
  answers. A code is held in memory until it is filled in on the sign-in's own site, and is never stored.
- CAPTCHAs are not solved: the app offers to show the window. A page nobody recognizes becomes a choice.

- The password and the session cookies are Keychain items; the database (`site_logins`) holds only
  name, address, user name and times. No message, log, audit event or tool result carries a
  password, and `LoginsSavePayload` prints without it.
- The password goes from the Keychain to the window worker only, which types it into a sign-in form
  only when the page's origin is exactly the saved one, in an isolated world, then drops it.
- An agent task calls `browser_use_login`; after a confirmed approval for that task the site's
  cookies are placed in the task's own headless context. The model sees the account's name, never
  the password or the cookies.
- `browser_use_login` is offered to agent tasks; plain chat does not have it.
- No detection is evaded: a site may refuse a controlled browser (Google often does). For Gmail and
  Calendar the OAuth link of Phase 6 is the reliable way.

**Effort** (`inference.effort`: low / medium / high). The engine worker rests after each step in
proportion to that step's own time (duty 30 / 60 / 100 %), so average GPU and CPU load really
falls and replies take longer. The reply itself is the same. It combines with the governor's
pacing and applies to a running reply.

**App language** (Settings › Appearance). Swift texts go through `L("…")`; `KoreanText.swift` holds
the Korean for interface, core messages, states, settings and tools. Texts without an entry stay
English, and a test fails when an `L` text has none.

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
| `<base>/models/embeddings/` | 0700 | GGUF embedding models (Phase 8.5) |
| `<base>/data/exports/memory-export-<ts>/` | 0700/0600 | `memory.export`: `memories.jsonl`, `memories.md`, optional `archive.jsonl` |
| `<base>/data/uploads/` | 0700 | the only folder `browser_upload` may read from (plain file names, no symlinks) |
| `<base>/run/browser/<uuid>/` | 0700 | throw-away Chromium profile of the running browser worker, removed on exit |
| `<base>/run/browser-worker.pgid` | 0600 | browser worker process group, swept after a crash |
| `<base>/logs/browser.log` | 0600 | browser worker stderr |
| `<base>/logs/screen-helper.log` | 0600 | screen helper stderr (no screen content) |
| `LocalAIAssistant.app/Contents/Library/LaunchAgents/com.localaiassistant.core.plist` | – | packaged mode: the core's LaunchAgent |

OAuth refresh tokens and cloud model keys are kept only in the macOS Keychain (generic passwords, this device only,
service names under `com.localaiassistant.accounts.`, reached through `LAINativeHelper`), never in
these files or in SQLite.
