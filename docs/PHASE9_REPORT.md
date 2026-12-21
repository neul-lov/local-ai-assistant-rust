# Phase 9: Integration and Production Hardening — verification report

Final integration across Phases 1–8.5: end-to-end communication of all components, dual-mode start
(LaunchAgent when packaged, app-managed in development), the `.app` bundle and DMG, leak audits under
sustained load, crash / corruption recovery, security boundaries, one verification command and CI, and
the documentation set.

Branch `phase9-integration`, based on `main` 8a91e7b (Phase 8–8.5 review fixes).

## Result on Linux (2026-12-21, `scripts/verify.sh --app --soak --keep-going`, exit 0)

| Step | Result |
|---|---|
| Rust tests, all crates | **690 passed, 0 failed**, 4 ignored (real-model tests, need model files) |
| IPC schemas match the contracts (`lai-core export-schemas --check`) | pass |
| `docs/REFERENCE.md` is current | pass |
| Core soak, 40 rounds (model switch, chat, agent task, screen on/off, schedule) | pass: 20 descriptors, 3 SQLite handles, 1 subprocess every round from the first to the 40th; nothing left after stop |
| Browser soak, 200 task sessions | pass: no browser context, session or worker left |
| Python engines tests | 9 passed |
| mypy --strict (engines, their tests, Python scripts) | added after Phase 9: no issues |
| Engine worker leak audit, 2000 generations + 20 cancelled | pass: < 64 KiB Python memory growth, no cancel tokens, threads or descriptors left |
| Packaging plists, shell scripts | pass |
| App bundle layout (`build_app.sh`, no signing off macOS) | pass |
| clippy | no errors (warnings are older code) |
| rustfmt on changed files | warning only: three files were not rustfmt-clean before this phase and were left as they are |
| Swift build and tests | **not run here** (macOS only) |

Not verified on Linux, by nature: everything under "What you need to run on your Mac" below.

## What was built

### End-to-end communication (`core/crates/lai-core/tests/e2e_integration.rs`)

One core over the real socket, with the real engine worker process and the scripted native helper
process: health of all 14 components in start order → model load → chat → long-term memory → agent
task with a tool (streamed events) → screen capture → automation status → scheduled reminder that fires →
resources and Resource Governor → embeddings status → sleep / wake → backup → clean stop (no subprocess,
socket, token or SQLite handle left; descriptors back to the baseline) → restart on the same data (chat
history, memory, the agent task and the schedule are all there) → a second clean stop.

### Dual-mode start

* `packaging/macos/com.localaiassistant.core.plist`: the LaunchAgent (`BundleProgram` inside the app,
  `RunAtLoad`, `KeepAlive.SuccessfulExit = false`, `ExitTimeOut` 30 s, `AssociatedBundleIdentifiers`).
* App (`LAIAssistantKit`): `CoreLaunchMode.detect()` and `CoreAgent` (`SMAppService.agent`). Packaged
  mode registers the agent and only connects (never launches or stops a process; approval in Login
  Items is reported to the user); development mode is unchanged.
* Core: a packaged core finds the engines in `Contents/Resources/engines` (`find_bundle_engines`, unit
  tested) and the helper next to itself; it logs `core.power` on sleep and wake.

### Bundle and DMG (`scripts/build_app.sh`)

Release core and Swift products, `Info.plist` from `packaging/macos/Info.plist.in`
(`com.localaiassistant.app`, menu bar app), the LaunchAgent, the engines' sources and an embedded Python
environment, codesign inside-out (ad hoc by default, hardened runtime with a real identity), `codesign
--verify --deep --strict`, then a drag-to-Applications DMG verified with `hdiutil verify`.

### Leak audits

| Where | What is counted |
|---|---|
| `lai-core/tests/soak.rs` | descriptors by kind (sockets, pipes, SQLite files) and live subprocesses after every round; all back to the baseline after stop |
| `lai-agent/tests/test_browser.rs` `repeated_task_sessions_…` | browser contexts in the worker, sessions, live workers |
| `core/engines/tests/test_leaks.py` | tracemalloc growth, threads, cancel tokens, descriptors |
| `apps/macos/Tests/…/Phase9Tests.swift` | `AppState` and `CoreConnection` released after shutdown (retain cycles), subprocesses, descriptors |

`LAI_SOAK_ROUNDS` sets the rounds; `scripts/verify.sh --soak` uses 40 (core), 200 (browser) and 2000
(engine worker).

### Crash and corruption recovery (`e2e_hardening.rs`)

* `SIGKILL` of a real `lai-core serve` in the middle of an agent task: the engine worker exits by itself
  (no orphan), the restart replaces the stale socket, takes the lock, marks the task `interrupted`, the
  database passes `PRAGMA quick_check`, and the core works normally.
* A corrupt database file: quarantined, the newest backup restored, health ok. **Fixed:** the recovery
  left no trace in the audit log (it is restored from the backup too); the core now records
  `storage.recovered` with the action, the reason and the file names.

### Security boundaries

* IPC (`e2e_hardening.rs`): token file 0600, run directory 0700, owner-only socket; a forged token is
  refused and audited; a new core start writes a new token, so an old one never works again.
* Credentials: secrets are refused by long-term memory; a secret typed into chat stays only in the
  user's own transcript (owner-only database file 0600) and never reaches memories, the audit trail or
  the logs. OAuth tokens stay in the Keychain (Phase 6 tests).
* Prompt injection (`e2e_injection.rs`): a Shortcut whose *name* tells the agent to run it; the scripted
  model obeys. The run waits for the user's confirmation and the helper never receives it; a refusal
  ends without a run; only an explicit approval of that exact run gets through, and the next task asks
  again.

### Verification and CI

* `scripts/verify.sh`: every check with one summary and a log (`dist/verify-<time>.log`); steps that
  cannot run on the machine are reported as `skip`, never `pass`.
* `.github/workflows/ci.yml`: Linux on every push and pull request.
* `.github/workflows/macos.yml`: by hand or for a `v*` tag on a macOS runner: bootstrap, Swift build and
  tests, soak audits, app and DMG as artifacts; signs with a Developer ID when the secrets
  `MACOS_CERT_P12`, `MACOS_CERT_PASSWORD`, `MACOS_SIGN_IDENTITY` are set.

### Documentation

[SETUP](SETUP.md) (development and packaged mode, permissions, models, accounts),
[TROUBLESHOOTING](TROUBLESHOOTING.md), [ARCHITECTURE](ARCHITECTURE.md) (new Phase 9 section: process
model, launch modes, hardening), [REFERENCE](REFERENCE.md) (every IPC message and database table,
generated by `scripts/gen_reference.py` and checked by `verify.sh`).

## What you need to run on your Mac

None of these can run on Linux; the code and scripts for them are in place.

1. `scripts/bootstrap.sh --dev --test-models`, then `scripts/verify.sh --soak --app --keep-going`.
   This adds `swift build`, `swift test` (including the new `Phase9Tests`: launch-mode detection, the
   shipped plist, sleep / wake / crash / relaunch / shutdown, retain-cycle and subprocess checks) and
   the signed (ad hoc) app and DMG. The Swift changes of this phase were written without a compiler:
   if `swift build` fails, send me the error.
2. Install `dist/LocalAIAssistant-<version>.dmg`, start the app, allow it in Login Items when asked.
3. `scripts/mac_lifecycle_check.sh`: launchd runs the bundled core, `SIGKILL` → restarted, `SIGTERM` →
   stays stopped, kickstart, restart, no orphaned engine worker. Then sleep the Mac, wake it, and run
   `scripts/mac_lifecycle_check.sh --after-wake`.
4. Permissions in packaged mode: turn screen capture on, check that macOS asks for Screen Recording for
   **Local AI Assistant** and that capture works after the core restarts.
5. Instruments (optional, deeper than the tests): Xcode › Open Developer Tool › Instruments › Leaks,
   attach to `LocalAIAssistant`, chat, switch models and open the dashboard for a few minutes; and
   Allocations on `lai-core`. The automated checks above cover descriptors, subprocesses and retain
   cycles of the app's long-lived objects, not every allocation.
6. Optional: `scripts/verify.sh --real` with real models in the models folder.

## Known limits

* If another core already holds the instance lock (a development core running beside the installed
  app), the LaunchAgent's core exits with status 3 and launchd retries every 10 s until the other one
  stops. Quit one of them (see TROUBLESHOOTING).
* The embedded Python environment is built on and for the Mac that ran `build_app.sh` (its base
  interpreter must stay installed); a Developer ID signature and notarization are needed to give the
  DMG to another Mac.
* In packaged mode sleep and wake reach the core through the app; with the app closed, the core keeps
  running across sleep but is not told about it.
* The rustfmt step only warns, since older files are not rustfmt-clean.
