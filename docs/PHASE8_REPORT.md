# Phase 8 report: Resource Governor

Phase 8 is Rust-only, like Phases 5 to 7. No new crate was added. It adds a system pressure monitor
(memory pressure, CPU load, thermal state, battery and power) sampled through `LAINativeHelper`, four
pressure levels with 3/5 hysteresis, a typed policy table that throttles six consumers, the
`governor` state in `resources.snapshot` / `dashboard.snapshot`, the `resources.adaptive_throttling`
setting with its toggle in Settings → Resources, and the `[governor]` config section. The 15 GB
model memory cap is untouched: the governor never reads or writes the model budget.

## Pieces

| Piece | Where | Role |
|---|---|---|
| Contracts | `lai-contracts` `components/governor.rs` (new), `components/resources.rs`, `settings.rs`, `config.rs` | `PressureLevel`, `PressureSample`, `classify`, `Hysteresis`, `GovernorPolicy` + `POLICY_TABLE`, `governed_setting`, `InferencePacing`, `GovernorState` (wire), `PressureSource` trait; `ResourceSnapshot.governor`; setting `resources.adaptive_throttling` (bool, default `true`); `[governor]` config (`source`, `sample_interval_ms`, `recorded_trace`) |
| Governor service | `lai-application` `governor.rs` (new) | `SystemGovernor`: the sampling loop (component `resource_governor`), hysteresis, transitions (log + audit `resources.governor_level`), level listeners, `govern()` setting wrapper, `pacing()`, the on/off switch; `RecordedPressureSource` replays a JSON-lines trace |
| Model pacing | `lai-application` `model_service.rs` | after the generation permit: wait `inference_delay_ms` (cancellable), then cap `max_tokens` by `max_response_fraction` (never below 16 tokens) |
| Snapshot | `lai-application` `memory.rs` | `ModelMemoryGovernor::snapshot()` carries the governor state; the budget it enforces is unchanged |
| Browser shedding | `lai-agent` `browser.rs` | `shed_sessions(keep)` closes idle sessions least-recently-used first; `open_session` and `housekeeping` use it, so a lower `browser.max_sessions` takes effect at once |
| Native sampling host | `lai-infra-screen` `pressure.rs` (new) | `NativePressure`: its own `LAINativeHelper` process (started on use, stopped after idle or when throttling is turned off) speaking `system.pressure` |
| Native helper | `apps/macos` `LAINativeHelperKit/SystemPressure.swift` (new), `HelperServer.swift` | `system.pressure`: `sysctl kern.memorystatus_vm_pressure_level`, `host_statistics64` (free + inactive + purgeable + speculative), `getloadavg` / `activeProcessorCount`, `ProcessInfo.thermalState`, `IOPSCopyPowerSourcesInfo`, `isLowPowerModeEnabled`. No permission needed |
| Wiring | `lai-core` `app.rs` | component `resource_governor` after `settings`, before `model_runtime`; governed setting lookups for scheduler, screen, browser, context and chat; level listener kicks the scheduler, re-arms the screen loop, runs browser housekeeping; settings listener forwards `resources.adaptive_throttling` |
| App | `RuntimeProtocol.swift`, `SettingsView.swift` | `GovernorState` and friends (optional on `ResourceSnapshot`, so an older core still decodes); Settings → Resources → "Adaptive throttling" toggle with the current level, reasons and last error |

## Levels and the hysteresis rule

`classify(sample)` takes the **worst** signal:

| Signal | REDUCED | CONSTRAINED | CRITICAL |
|---|---|---|---|
| memory pressure (kernel) | | warning | critical |
| available memory (of total) | < 20 % | < 10 % | < 5 % |
| CPU load per core (1-min load average / active cores) | ≥ 0.85 | ≥ 1.5 | |
| thermal state | fair | serious | critical |
| power | on battery, Low Power Mode | battery ≤ 20 % | battery ≤ 5 % |

The level in force moves only through `Hysteresis` (exact rule):

* A sample **above** the current level counts toward escalation; after **3 consecutive** such samples
  the level becomes the **lowest** level among those 3 (a single spike in a run of milder samples does
  not over-escalate).
* A sample **below** the current level counts toward de-escalation; after **5 consecutive** such
  samples the level becomes the **highest** level among those 5 (recovery stops at the worst recent
  reading).
* A sample **at** the current level, or on the **other side** of it, resets both counts.
* A failed sample (helper error, unreadable trace) counts for nothing: it neither advances nor resets
  a count; `failed_samples` and `last_error` record it.
* `resources.adaptive_throttling` off: the level is NOMINAL at once (a transition with reason
  `resources.adaptive_throttling=off` is recorded and listeners are told), nothing is sampled and the
  helper process is stopped. Turning it on starts again from NOMINAL with fresh counts.

At the default 5 s interval, escalation takes ~15 s of sustained pressure and recovery ~25 s.

## Policy table (`POLICY_TABLE`)

| Policy field | NOMINAL | REDUCED | CONSTRAINED | CRITICAL | Applies to |
|---|---|---|---|---|---|
| `inference_delay_ms` | 0 | 250 | 1000 | 3000 | wait before each generation (`ModelService`) |
| `max_response_fraction` | 1 | 1 | 0.5 | 0.25 | reply token limit (floor 16) |
| `context_budget_fraction` | 1 | 0.75 | 0.5 | 0.25 | `memory.context_token_budget` (floor 4 000) |
| `background_consolidation` | on | on | **off** | **off** | `memory.auto_consolidate` (prepare-threshold consolidation; the urgent in-line one still runs) |
| `scheduler_max_concurrent` | 4 | 2 | 1 | 1 | upper bound on `scheduler.max_concurrent_tasks` |
| `screen_interval_multiplier` | ×1 | ×2 | ×4 | **0 = periodic capture paused** | `screen.capture_interval_seconds` (cap 3 600 s; user-requested captures still work) |
| `browser_max_sessions` | 8 | 2 | 1 | 1 | upper bound on `browser.max_sessions` (idle sessions shed LRU-first) |
| `browser_memory_fraction` | 1 | 1 | 0.75 | 0.5 | `browser.memory_limit_mb` (floor 256 MB) |

Invariant (tested): every governed value is **at most what the user's setting asks for** (a smaller
count, budget or limit, a longer interval or none, a background job off). NOMINAL's caps equal the
settings' own maxima, so NOMINAL passes every valid value through. `resources.model_memory_budget_bytes`
is not a governed key: the model budget and its 15 GB hard cap are identical at every level.

## IPC, schemas, settings, config

* **No new message types.** `resources.snapshot_result.snapshot` and
  `dashboard.snapshot_result.resources` gain a required `governor` object (`GovernorState`): `enabled`,
  `level`, `since`, `last_transition` (`from`, `to`, `at`, `reasons`), `sampled_level`, `reasons`,
  `signals` (`PressureSample`), `sampled_at`, `pending` (`toward`, `samples`, `needed`), `source`
  (`native` / `recorded` / `none`), `sample_interval_ms`, `samples`, `failed_samples`, `last_error`,
  `helper_pid`, `policy` (`GovernorPolicy`).
* `schemas/ipc/v1/server_message.schema.json`: new `$defs` `PressureLevel`, `MemoryPressure`,
  `ThermalState`, `PowerSource`, `PressureSample`, `GovernorPolicy`, `GovernorTransition`,
  `GovernorPending`, `GovernorState`; `ResourceSnapshot.governor` required. Examples
  `resources.snapshot_result.json` and `dashboard.snapshot_result.json` updated (REDUCED, thermal fair).
* Setting `resources.adaptive_throttling` (bool, default `true`) through `settings.get` / `settings.update`.
* Config `[governor]`: `source = "native" | "recorded" | "none"` (default `native`),
  `sample_interval_ms` (default 5 000, 20..600 000), `recorded_trace` (required for `recorded`).
* Helper op `system.pressure` (no arguments) → the `PressureSample` fields in snake_case.
* Audit event `resources.governor_level` (`from`, `to`, `reasons`) per transition.

## Verification

Run on macOS (Apple Silicon, on battery during the run):

* `LAI_TEST_PYTHON=/opt/homebrew/bin/python3.12 cargo test --workspace --no-fail-fast`:
  **648 passed, 0 failed, 3 ignored** (68 test binaries; Phase 7 baseline was 620). New Phase 8 tests:
  * `lai-contracts` governor unit tests (7): policy table order, worst-signal classification,
    3-up / 5-down hysteresis, count reset at or across the level, governed values never exceed the
    user's settings, screen interval only grows or pauses, levels only tighten.
  * `lai-application --test test_governor` (16), all through the real `RecordedPressureSource`:
    one-level-at-a-time escalation and de-escalation, **all 12 direct level-to-level transitions**,
    a 2-sample spike does not escalate (pending reported), escalation settles on the mildest of three,
    recovery settles on the worst of five and a relapse restarts it, **each signal** (memory
    available ×3, memory pressure, thermal ×3, CPU ×2, battery ×3, Low Power Mode) drives its level
    and reason, trace replay (last repeats, appended lines read next, rewind), failed samples count
    for nothing, throttling off → NOMINAL + pass-through + on starts over, audit events, **each
    consumer's governed value at each level** (and the model budget unchanged), never more than the
    user's setting, the sampling loop runs on its interval and stops, no sampling while off, no source.
  * `lai-application --test test_scheduler` +1: the real `SchedulerService` with governed settings —
    two agent tasks with `max_concurrent_tasks = 4` run together at NOMINAL, one at a time at
    CONSTRAINED, and both finish.
  * `lai-agent --test test_browser` +1: the real `BrowserManager` with governed settings — CONSTRAINED
    sheds idle sessions LRU-first down to one, a new session replaces the idle one, calm restores 4.
  * `lai-core --test e2e_governor` (2), real core over its real socket:
    1. recorded trace: NOMINAL → REDUCED (thermal fair) → CONSTRAINED (8 % memory) → CRITICAL (thermal
       critical) → NOMINAL, checking at each level `resources.snapshot.governor` (transition, reasons,
       signals, policy), **a real generation's pacing delay and reply length** (40 → 40 / 20 / 16
       tokens, ≥ 250 / 1000 / 3000 ms), `context.status.limit_tokens` (24 000 → 18 000 / 12 000 /
       6 000), `screen.status.capture_interval_seconds` (30 → 60 / 120 / 0), `budget_bytes` and
       `hard_cap_bytes` = 15 GB throughout; `settings.update resources.adaptive_throttling=false` under
       CRITICAL → NOMINAL at once, everything back to the user's values, sampling stops; on again →
       re-escalates; audit trail, `dashboard.snapshot` and `system.health`.
    2. `native` source with a real helper **process** (`fake_helper.py`, `system.pressure` from a
       trace): `helper_pid` alive, escalation to CONSTRAINED, turning throttling off stops the process,
       on starts a new one, stopping the core leaves no process.
  * `lai-core --test e2e_governor_native` (1), real core + **real Swift `LAINativeHelper`**: live
    readings of this Mac decode as `PressureSample`, `sampled_level` / `reasons` match `classify`,
    no failed samples, off stops the helper. Observed: 24 GiB total, ~10 GiB available, load 0.29,
    thermal nominal, battery 38 % → REDUCED (`on_battery`).
  * `lai-core --test smoke`: `resource_governor` in the health component list.
* `cargo clippy --workspace --all-targets`: exit 0, **0 errors**; 789 warning lines (baseline 783):
  the additions are the workspace-wide `result_large_err` lint on the new `LaiResult` functions and
  the per-binary summary lines of the new test targets. No new lint category.
* `cargo run -p lai-core -- export-schemas --check`: `ok: 131 files match, 128 examples validate`.
* `swift build`: OK. `swift test`: **104 passed** (36 + 40 + 28; Phase 7 was 102): new
  `HelperProcessTests.systemPressureReportsThisMac` (the built helper's `system.pressure`, every key,
  value sets, total memory = `ProcessInfo.physicalMemory`) and `WireProtocolTests.governorStateDecodes`
  (strict decode of the example, older-core snapshot without `governor`); `dashboardFieldsDecode`
  checks the governor; `CoreEndToEndTests` health list includes `resource_governor`;
  `Phase5EndToEndTests` waits for the governor's first sample and leaves its helper out of the
  screen-helper count. The Swift end-to-end suites run against the rebuilt `core/target/release/lai-core`.

### Not verified on real hardware

* Thermal states other than `nominal`, kernel memory pressure `warning` / `critical`, and Low Power
  Mode were not produced on a real Mac: those paths are covered by recorded traces and the fake
  helper only. The Swift mapping (`pressureName`, `thermalName`) is straightforward but untested
  against a live warning/critical reading.
* The AC-power branch of the IOKit reading was not observed (the Mac was on battery throughout); an
  Intel Mac and a Mac without a battery (no `kIOPSInternalBatteryType`) were not tried.
* Pacing was measured with the fake engine only (no model downloads); the effect on a real
  llama.cpp / MLX generation's latency was not measured.
* The SettingsView toggle compiles and its binding uses the existing `SettingToggle`; it was not
  clicked through in the running app.

### Behaviour to be aware of

* With the defaults, a MacBook **on battery sits at REDUCED** (250 ms before each reply, context
  ×0.75, at most 2 scheduled tasks and 2 browser sessions, screen interval ×2). This is the brief's
  "battery/power" signal; turning `resources.adaptive_throttling` off restores the old behaviour.
* The governor uses its own on-demand `LAINativeHelper` process (like the Keychain and automation
  helpers), so with throttling on there is one more helper process while the core runs. Tests default
  `governor.source = "none"` so earlier helper-count tests are unaffected.

## Later update

See [IMPROVEMENTS_REPORT.md](IMPROVEMENTS_REPORT.md) for the follow-up work on this phase (pacing, agent screen context, downloads, GPU, seed).
