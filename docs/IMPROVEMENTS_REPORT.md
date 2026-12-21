# Improvements report: pacing, agent screen context, downloads, GPU, seed

Five improvements on top of Phases 2, 4, 5 and 8. The architecture, layer boundaries, IPC protocol
version and security model are unchanged; new IPC fields are optional or carry defaults, and every
new setting defaults to the old behaviour except downloads (see 3).

Verified on Linux (x86_64): `scripts/verify.sh` (Rust tests, schemas, engines tests, mypy, the
pacing benchmark with the fake engine). **Not verified yet (needs the Mac):** the Swift code
(settings rows, `GPUActivity`, the helper's new `system.pressure` fields), real MLX / llama.cpp
pacing and seeds, real Chromium downloads, and real GPU readings. Those parts are written but not
compiled or run here.

## 1. Resource-aware inference pacing (MLX, llama.cpp)

* `GovernorPolicy.token_pause_ms` (0 / 15 / 60 / 200 ms for NOMINAL / REDUCED / CONSTRAINED /
  CRITICAL, capped at `MAX_TOKEN_PAUSE_MS` = 1 s) → `InferencePacing` → `GenerationRequest.pace_ms`.
* The engine worker (`core/engines/src/lai_engines/worker.py`) waits between generation steps with
  `cancel.wait(pause)`. Both engines are lazy generators, so the wait suspends the engine itself:
  * **llama.cpp**: `Llama.generate` evaluates the next token only when asked, so no compute runs
    during the pause.
  * **MLX**: `mlx_lm.generate_step` queues one step ahead (`mx.async_eval`), so the GPU finishes
    that one step and then idles for the rest of the pause.
  * KV cache and sampler state stay in the suspended generator; nothing is recomputed. Tokens are
    streamed as they are made (no output buffering, no artificial streaming delay).
* Dynamic: a level change calls `ModelService::apply_pacing`, which sends the new pause to running
  generations (`EngineHost::set_pace`, worker op `pace`).
* Cancellation ends a pause at once; pauses are clamped in the core and again in the worker;
  `pace` for an unknown generation is ignored.
* Tests: `test_worker.py` (pacing, live change, cancel during a pause, CPU utilization falls with
  the same total work), `host_worker.rs` `paced_generation_spaces_steps_and_follows_a_new_pace`,
  `e2e_governor.rs` (pauses at each level; a level change reaches a running generation),
  `governor.rs` unit tests.
* Benchmark: `scripts/bench_throttling.py` (also a `verify.sh` step). Fake engine, 20 ms CPU per
  step, 30 tokens (Linux, this run): pause 0 → 46.5 tok/s, CPU utilization 1.05; 15 ms → 27.4,
  0.62; 60 ms → 12.3, 0.28; 200 ms → 4.5, 0.10, with the same CPU seconds in total.
* **Mac:** run `scripts/bench_throttling.py --engine mlx --model <dir>` and `--engine llama_cpp
  --model <gguf>`; watch `sudo powermetrics --samplers gpu_power -i 500` for GPU idle time during
  pauses. GPU time is not measured by the script (no supported per-process counter).

## 2. Screen context for agents (Phase 5)

* New agent tool `screen_read` (`core/crates/lai-agent/src/screen_tools.rs`), wired in `app.rs`.
  It reuses `ScreenService` (no capture of its own): consent (`screen.capture_enabled`, off by
  default), excluded apps, secure-field redaction and retention all apply.
* Permission: a `screen.capture` grant for resource `screen` per task (once, session or always as
  the user chooses). With capture off it fails at once and asks nothing.
* The text is untrusted (the task becomes tainted) and **memory-only**: the model sees it, the
  task's steps and the archive store a placeholder (`ToolSpec::memory_only`, agent
  `memory_only_record`), so screen text is still never written to disk.
* Tests: `e2e_agent_screen.rs` (capture off → refused without a question or capture; on →
  approval, the model receives the text as untrusted data, no table in the database contains it,
  retention 0 discards it, excluded app never read).

## 3. Browser downloads (Phase 4)

* `core/crates/lai-infra-browser/src/downloads.rs` + worker integration; `BrowserManager` sends the
  downloads folder and limits with `configure`; agent tool `browser_downloads` (list, `cancel`).
* Settings: `browser.downloads_enabled` (default **on**), `browser.download_timeout_seconds`
  (default 300), `browser.download_max_mb` (default 200). Folder: `<data>/downloads` (0700, a
  symlink or non-directory is refused).
* Safety: Chromium saves by GUID in a private staging folder (`allowAndName`); only downloads from
  a session's page and an allowed origin are kept; the final file is created with
  `O_EXCL | O_NOFOLLOW`, mode 0600, a sanitized unique name, and `com.apple.quarantine` on macOS.
  Too large, too slow, cancelled, interrupted or session closed → no file, staging removed.
  Finished downloads are audited without content. Nothing opens or runs downloaded files.
* Tests: `downloads.rs` unit tests (names, traversal, duplicates, symlinks, size), `host_worker.rs`
  `test_downloads_are_isolated_limited_and_cleaned_up` (fake Chromium), `test_browser.rs`
  (configure, list, cancel, audit, turning off, symlinked folder refused).
* **Mac / real Chromium:** not run here (`test_real_chromium_*` are ignored without Chromium).

## 4. GPU / Metal monitoring (Phase 8)

* `PressureSample` gets optional `gpu_utilization`, `gpu_other_utilization`,
  `gpu_memory_in_use_bytes` (absent = not available; never estimated).
* Helper: `apps/macos/Sources/LAINativeHelperKit/GPUActivity.swift` reads the IOKit registry with
  public calls (`IOAccelerator` `PerformanceStatistics`; per-process `AppUsage`
  `accumulatedGPUTime`). The core sends its own pids (`exclude_pids`) so other apps' share can be
  told apart.
* Fallbacks: no per-process data → the device total counts as other apps' only while the
  assistant runs no inference; no data at all → no GPU signal. Limitation: these registry keys
  are undocumented and may change between macOS releases.
* Policy: other apps' GPU use ≥ 50 % → REDUCED, ≥ 85 % → CONSTRAINED; the existing pacing then
  makes inference yield. CPU, memory, thermal and battery signals are unchanged.
* Tests: `governor.rs` unit tests, `test_governor.rs` (own inference vs idle, helper share wins),
  `e2e_governor.rs` (pids sent to the helper, GPU sample raises the level).
* **Mac:** `GPUActivity.swift` is not compiled here; run `swift test` and `scripts/verify.sh` on the
  Mac, and check `resources.snapshot` → `governor.signals` while a game or video export runs.

## 5. Engine-specific parameters (Phase 2)

* Added `inference.llama_cpp.seed` and `inference.mlx.seed` (-1 = random, else 0..2³¹-1) to the
  existing per-engine options (the repetition penalties were added before). With a seed the
  sampler is re-seeded before each reply. Validated in the core and again in the worker.
* Tests: `test_worker.py`, `host_worker.rs`, `e2e_model_runtime.rs`, `test_services.rs`.
* **Mac:** seeds with real MLX / llama.cpp are not checked here.
