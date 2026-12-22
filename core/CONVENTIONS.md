# Rust port conventions

This workspace is a port of the Python core in `local-ai-assistant` (reference checkout:
`/home/claude/local-ai-assistant/core`, package `src/lai_core`). The port must stay wire- and
storage-compatible: same IPC frames and JSON payloads (the checked-in JSON Schemas under
`/schemas/ipc/v1` are the source of truth), same SQLite schema and migrations (copy the `.sql`
files verbatim), same config file / env var names, same file layout under the base directory.

## Crates and layer rules (mirror the Python packages)

| Python package          | Rust crate            | May depend on                                   |
|-------------------------|-----------------------|-------------------------------------------------|
| `lai_core.contracts`    | `lai-contracts`       | nothing in the workspace                        |
| `lai_core.platform`     | `lai-platform`        | contracts                                       |
| `lai_core.infrastructure` (config, logging, correlation) | `lai-infrastructure` | contracts, platform |
| `lai_core.infrastructure.ipc` | `lai-infra-ipc` | contracts, platform, lai-infrastructure |
| `lai_core.infrastructure.db` (+ `models/registry.py`) | `lai-infra-db` | contracts |
| `lai_core.infrastructure.models` | `lai-infra-models` | contracts |
| `lai_core.infrastructure.browser` | `lai-infra-browser` | contracts |
| (Rust only, Phase 5) screen helper host | `lai-infra-screen` | contracts |
| (Rust only, Phase 6) Google OAuth, Gmail, Calendar, loopback | `lai-infra-accounts` | contracts |
| (Rust only, routing) cloud chat models | `lai-infra-cloud` | contracts |
| `lai_core.application`  | `lai-application`     | contracts only                                  |
| `lai_core.application` (agent, tools, browser, phase 3-6 handlers) | `lai-agent` | contracts, lai-application |
| `lai_core.bootstrap`    | `lai-core` (binary)   | everything (composition root)                   |

Python `Protocol`s become `#[async_trait] pub trait X: Send + Sync` in contracts; implementations
live in the infrastructure crates / application and are wired as `Arc<dyn X>` in `lai-core`.

## Models

* Pydantic `StrictModel` (extra=forbid, strict, frozen) -> `#[derive(Clone, Debug, PartialEq,
  Serialize, Deserialize)] #[serde(deny_unknown_fields)]`. Field names and JSON keys identical.
* `Optional[X] = None` -> `Option<X>` with `#[serde(default)]`; it still serializes as `null`
  (do NOT skip it: Swift decoders and the schemas expect the key).
* Defaults -> `#[serde(default = "fn")]` with the same value.
* `datetime` -> `lai_contracts::base::Timestamp` (Pydantic wire form, see base.rs).
* `StrEnum` -> `crate::str_enum!` macro (see base.rs).
* `Literal[...]` single value discriminators -> part of the enclosing tagged enum.
* Field constraints (`Field(ge=.., le=.., max_length=..)`) -> a `validate(&self) -> LaiResult<()>`
  method where the Python model has a cross-field validator, or where the value arrives from the
  wire and is not covered by the JSON Schema. Inbound IPC payloads are schema-validated by the
  codec first, so plain range checks on payload fields are already enforced there.
* `dict[str, JsonValue]` -> `JsonMap`; `JsonValue` -> `serde_json::Value`.
* UUIDs -> `uuid::Uuid` (lowercase hyphenated on the wire).

## Errors

Python's `LaiError` hierarchy -> `lai_contracts::errors::LaiError { kind, code, message, details,
request_id, reason, info }` and `LaiResult<T>`. Use the named constructors in errors.rs
(`LaiError::not_found(..)`, `::conflict(..)`, ...). Keep messages identical where tests or the
Swift app may show them.

## Async and concurrency

tokio multi-thread runtime. Blocking SQLite work runs on `tokio::task::spawn_blocking` (or a
dedicated DB thread). `asyncio.Lock` -> `tokio::sync::Mutex`; `asyncio.Event` -> `tokio::sync::Notify`
or `watch`; ContextVar request correlation -> `tokio::task_local!`.

## Tests

Port the Python tests next to the code (`#[cfg(test)]` unit tests, `tests/` integration tests).
Anything that needs macOS (peer credentials via `getpeereid`, `proc_pid_rusage` footprint, MLX)
gets `#[cfg(target_os = "macos")]` or `#[ignore = "macOS only"]` and a Linux fallback where the
Python code had one. Run `cargo test` with `CARGO_TARGET_DIR=/home/claude/lai-target` so build
output stays outside the repo.

## Style

* `cargo fmt`; no `unsafe` outside `lai-platform` (libc calls).
* Keep the Python module docstrings as Rust `//!` docs, shortened.
* Commit messages in English; never commit `target/`.

## Infrastructure split

The Python `infrastructure` package is split into several crates so they compile independently.
Crates other than `lai-infrastructure` log through the `log` crate facade; `lai-infrastructure`
installs the JSON-lines backend. Where a Python infrastructure module imported a sibling package
(for example `models/discovery.py` importing the SQLite model registry), the Rust crate defines a
small trait and the composition root (`lai-core`) wires the concrete type in.
