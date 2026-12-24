# Local AI Assistant (Rust core)

Derived from [local-ai-assistant](https://github.com/neul-lov/local-ai-assistant). The original
project stays as it is; this repository ports its Python Agent Core (`core/`) to Rust.

What stays the same:

* the SwiftUI menu bar app (`apps/macos`, copied from the original),
* the IPC protocol and its JSON Schemas (`schemas/ipc/v1`, unchanged),
* the SQLite schema and migrations,
* the layer rules (contracts → application / infrastructure / platform → bootstrap), now as Cargo crates.

Status: Phases 1 to 4 of the original project are ported. Phase 5 (Screen Engine, `LAINativeHelper`),
Phase 6 (Account Hub: Google OAuth, Gmail and Calendar tools), Phase 7 (Computer Control and Task
Scheduler), Phase 8 (Resource Governor) and Phase 8.5 (Korean embeddings and hybrid retrieval) exist in
this repository only, see [docs/PHASE5_REPORT.md](docs/PHASE5_REPORT.md),
[docs/PHASE6_REPORT.md](docs/PHASE6_REPORT.md), [docs/PHASE7_REPORT.md](docs/PHASE7_REPORT.md),
[docs/PHASE8_REPORT.md](docs/PHASE8_REPORT.md) and [docs/PHASE8_5_REPORT.md](docs/PHASE8_5_REPORT.md).
Phase 9 (integration and production hardening: launch modes, app bundle and DMG, leak and
recovery audits, `scripts/verify.sh`) is described in [docs/PHASE9_REPORT.md](docs/PHASE9_REPORT.md).
Later improvements (inference pacing between steps, screen context for agents, browser downloads, GPU
monitoring, seeds) are in [docs/IMPROVEMENTS_REPORT.md](docs/IMPROVEMENTS_REPORT.md).
Answers come from a free cloud model by default, private work and fallbacks from local models that are
loaded only when needed: [docs/ROUTING_REPORT.md](docs/ROUTING_REPORT.md).
Resource use and speed, with numbers and how to measure them: [docs/OPTIMIZATION_REPORT.md](docs/OPTIMIZATION_REPORT.md).
Differences from the Python core are listed in [docs/PORTING.md](docs/PORTING.md).

## Layout

| Path | Content |
|---|---|
| `core/` | Cargo workspace: the `lai-core` binary and its crates (`core/crates/*`, see [core/CONVENTIONS.md](core/CONVENTIONS.md)) |
| `core/engines/` | Python package `lai_engines`: the model engine worker (MLX / llama.cpp), started by the core |
| `apps/macos/` | SwiftUI menu bar app and the Screen Engine helper `LAINativeHelper` (SwiftPM) |
| `schemas/ipc/v1/` | IPC JSON Schemas and canonical examples |
| `scripts/` | `bootstrap.sh`, `verify.sh`, `build_app.sh`, `gen_reference.py`, `export_schemas.sh`, `tiny_models.py` |
| `packaging/macos/` | Info.plist template and the core's LaunchAgent plist |

## Setup

Needs a Rust toolchain (1.80 or newer), Python 3.12 or newer for the model engines, and, for the app,
macOS with Xcode (Swift 6).

```bash
scripts/bootstrap.sh                 # cargo build --release + <repo>/.venv with core/engines installed
scripts/bootstrap.sh --test-models   # also the writers for the tiny test models (Swift end-to-end tests)
```

Options: `--debug` (debug build), `--no-venv` (Rust only), `--extras LIST` (engine extras from
`core/engines/pyproject.toml`: `mlx`, `llama`; default `mlx,llama` on macOS, none elsewhere),
`--dev` (pytest for the engines). Pick the interpreter with `PYTHON=/path/to/python3.12`.

The same by hand:

```bash
cd core && cargo build --release && cd ..         # → core/target/release/lai-core
python3.12 -m venv .venv
CMAKE_ARGS="-DGGML_METAL=on" .venv/bin/pip install -e "core/engines[mlx,llama]"   # llama-cpp-python builds from source
```

## Run

```bash
core/target/release/lai-core serve                # run the core (foreground; SIGTERM/SIGINT to stop)
core/target/release/lai-core ping | health | backup | check-config
scripts/export_schemas.sh                         # regenerate schemas/ipc/v1 from lai-contracts

cd apps/macos && swift build && .build/debug/LocalAIAssistant   # menu bar app; launches lai-core if not running
```

`swift build` also builds `LAINativeHelper`, the Screen Engine helper. The core starts it only while screen
capture is on (Settings → Screen privacy; off by default) and finds it through `$LAI_NATIVE_HELPER`, next to
`lai-core`, or in `apps/macos/.build/{release,debug}`. macOS asks for Screen Recording (and Accessibility, to
black out password fields) for the app that started the core: grant them in System Settings → Privacy &
Security, then restart that app.

The core runs engine workers with `$LAI_ENGINE_PYTHON`, else `<repo>/.venv/bin/python`, else `python3`
on `PATH`, and puts `core/engines/src` on `PYTHONPATH`. The app finds the core through `$LAI_CORE_BINARY`,
else a checkout (a directory with `core/Cargo.toml`) above the app executable or at `$LAI_REPO_ROOT`,
using `core/target/release/lai-core`, else `core/target/debug/lai-core`.

Models go in `~/Library/Application Support/LocalAIAssistant/models/` (a `.gguf` file or an MLX folder).
`.venv/bin/python scripts/tiny_models.py /tmp/tiny` writes the tiny real models the tests use.

## Test

```bash
scripts/verify.sh                                           # everything this machine can check, one summary
cd core && cargo test                                       # all crates (macOS-only tests are cfg'd or ignored elsewhere)
cd core/engines && ../../.venv/bin/python -m pytest -q      # engine worker (install with --dev)
cd core/engines && ../../.venv/bin/python -m mypy           # mypy --strict on the engines and their tests
cd apps/macos && swift test                                 # app; end-to-end suites need the built core and .venv
```

The Swift end-to-end suites are skipped (with a recorded reason) when `lai-core` is not built or the
`.venv` is missing; the real-engine suites also need `scripts/bootstrap.sh --test-models`.

## Docs

* Development environment and commands: [docs/ENVIRONMENT.md](docs/ENVIRONMENT.md)
* Architecture and layer rules: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
* Port notes and differences: [docs/PORTING.md](docs/PORTING.md)
* Phase reports of the original project: [Phase 1](docs/PHASE1_REPORT.md), [Phase 2](docs/PHASE2_REPORT.md),
  [Phase 3](docs/PHASE3_REPORT.md), [Phase 3.5](docs/PHASE3_5_REPORT.md), [Phase 4](docs/PHASE4_REPORT.md)
* Phase 5 (this repository only): [Screen Engine](docs/PHASE5_REPORT.md)
* Phase 6 (this repository only): [Account Hub](docs/PHASE6_REPORT.md)
* Phase 7 (this repository only): [Computer Control and Task Scheduler](docs/PHASE7_REPORT.md)
* Phase 8 (this repository only): [Resource Governor](docs/PHASE8_REPORT.md)
* Phase 8.5 (this repository only): [Korean embeddings and hybrid retrieval](docs/PHASE8_5_REPORT.md)
* Phase 9 (this repository only): [Integration and production hardening](docs/PHASE9_REPORT.md)
* Hybrid model routing (this repository only): [Cloud first, private work local](docs/ROUTING_REPORT.md)
* Setup (development and packaged mode): [docs/SETUP.md](docs/SETUP.md)
* Troubleshooting: [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md)
* IPC messages and database tables: [docs/REFERENCE.md](docs/REFERENCE.md)
* IPC JSON Schemas: [schemas/ipc/v1](schemas/ipc/v1)
