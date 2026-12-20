# Porting notes: Python core to Rust

This repository is derived from `local-ai-assistant` (main at 0070a6b). The Python Agent Core in
`core/src/lai_core` was ported to a Rust Cargo workspace in `core/`. The macOS app, the IPC JSON
Schemas and the documents were copied and kept, apart from the changes listed below.

## What stays the same

* **IPC protocol.** Same Unix socket, uint32 big-endian length + JSON envelope framing, peer UID
  check, token hello, message types and payloads. Every checked-in example under
  `schemas/ipc/v1` round-trips through the Rust types byte for byte (as JSON values).
* **Database.** Same SQLite schema; the five migration files are copied verbatim and checksums match.
  A database created by the Python core opens in the Rust core and the other way round (checked by
  hand in both directions during the port).
* **Base directory layout, file modes, config file and `LAI_<SECTION>__<FIELD>` env overrides,
  JSON-lines log format, settings keys, ranges and defaults, error codes, the 15 GB model memory
  cap, agent limits, prompt texts.**
* **Layer separation.** Each Python package is a crate (see `core/CONVENTIONS.md`). A test
  (`crates/lai-core/tests/import_layers.rs`) enforces the allowed dependencies.

| Python package                  | Rust crate                                  |
|---------------------------------|---------------------------------------------|
| `lai_core.contracts`            | `lai-contracts`                             |
| `lai_core.platform`             | `lai-platform`                              |
| `lai_core.infrastructure`       | `lai-infrastructure` (config, logging, correlation), `lai-infra-ipc`, `lai-infra-db`, `lai-infra-models`, `lai-infra-browser` |
| `lai_core.application`          | `lai-application`, `lai-agent`              |
| `lai_core.bootstrap`            | `lai-core` (binary and library)             |

## What is different

* **Model engines stay in Python.** MLX has no stable Rust API, so the engine worker
  (MLX and llama.cpp) is a small standalone Python package, `core/engines` (`lai_engines`), with
  the same JSON-lines protocol as before. The Rust core starts it with `LAI_ENGINE_PYTHON`, else
  `<repo>/.venv/bin/python`, else `python3`, and adds `core/engines/src` to `PYTHONPATH`.
  With `LAI_ENGINES_FAKE=1` the worker loads a scripted fake engine (used by tests).
* **Browser worker is Rust.** It is the hidden subcommand `lai-core browser-worker` instead of a
  separate Python process. Protocol, Chromium flags, limits and error reasons are unchanged.
* **Launching.** The app runs `lai-core serve --base-dir <dir>`: `$LAI_CORE_BINARY`, else
  `core/target/release/lai-core` (then `debug`) in a checkout found from the app, else
  `$LAI_REPO_ROOT`. Build with `scripts/bootstrap.sh` or `cd core && cargo build --release`.
* **Schemas are the source of truth.** The Python core generated JSON Schemas from Pydantic models.
  The Rust core embeds the checked-in schemas; `lai-core export-schemas --out DIR` writes them and
  `--check` verifies the files on disk, the message type lists, the error codes and that every
  example validates and round-trips.
* **CLI output** prints the whole response envelope, pretty-printed. Exit codes match Python.
* **Error texts.** Validation and JSON parse messages follow Rust (serde/jsonschema) wording, close
  to Pydantic but not identical. OS error texts use Rust wording. Error codes are unchanged.
* **Linux.** `serve` still requires macOS, but `LAI_ALLOW_NON_DARWIN=1` allows Linux for tests.
  Peer credentials use `SO_PEERCRED` and memory use `/proc` on Linux.
* **Small behaviour notes.**
  * `MemoryChanges` cannot express "set to null", so `object` and `superseded_by` cannot be
    cleared by a correction (None means unchanged).
  * A cancelled streaming reply that is being saved finishes saving in a background task.
  * A CDP message over 64 MiB is treated as Chromium having exited.
  * Rotated log files are also 0600.

## Added after the port: Phase 5 Screen Engine

Phase 5 exists only in this repository (see [PHASE5_REPORT.md](PHASE5_REPORT.md)). It adds the crate
`lai-infra-screen`, the `screen.*` IPC messages, the setting `screen.capture_interval_seconds`, the field
`breakdown.screen` of `ContextStatus`, and the Swift helper `LAINativeHelper`. A Python core does not know the
new messages and would reject them; the database schema is unchanged.

## Added after the port: Phase 6 Account Hub

Phase 6 exists only in this repository (see [PHASE6_REPORT.md](PHASE6_REPORT.md)). It adds the crate
`lai-infra-accounts`, the `accounts.*` IPC messages, the `[accounts]` config section, five agent tools and the
Keychain operations of `LAINativeHelper`. It also adds **migration 0006** (`accounts`): the Python core does not
know it, so a database this core has opened is no longer usable by the Python core.

## Bugs found during the port

* `is_private_host("::")` overflowed (Rust port only, fixed).
* IDNA kept `ß` instead of mapping to `ss` (Rust port only, fixed).
* The memory export folder could get mode 0600 while the IPC server briefly narrowed the umask;
  it is now set to 0700 explicitly.

## Tests

`cd core && cargo test --workspace` on Linux: 530 passed, 0 failed, 3 ignored (453 before Phase 5, 491
before Phase 6).
`cd core/engines && python3 -m pytest -q`: 8 passed.

Ignored, because they need things this Linux build machine does not have:

* two real-Chromium browser tests (`--ignored`, optionally `LAI_TEST_CHROMIUM=<path>`),
* the real-model test (`LAI_REAL_MODEL=1 cargo test -- --ignored`).

Not run at all here:

* The Swift app and its tests (no Swift toolchain on Linux). The launcher and test changes were
  reviewed by reading only.
* macOS-only code paths at runtime (`getpeereid`, `phys_footprint`, MLX). All crates except
  `lai-infra-db` and `lai-core` type-check for `aarch64-apple-darwin`; those two need the macOS
  SDK to cross-compile bundled SQLite.
