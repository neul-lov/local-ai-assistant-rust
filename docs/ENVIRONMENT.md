# Development environment (inspected 2026-12-18)

| Item | Finding |
|---|---|
| OS | macOS 27.2.1 (build 26B131), Darwin 27.2.0 |
| Hardware | Apple M5, arm64, 10 cores, 24 GiB RAM, ~64 GiB free disk |
| Xcode | 27.3 (27C47) at `/Applications/Xcode.app` — full Xcode, XCTest.framework and Testing.framework present |
| Swift | 6.4.4 (swiftlang-6.4.4.3.6), target arm64-apple-macosx27.2.0 |
| Python | system `/usr/bin/python3` 3.9.6 (too old, unused); Homebrew 3.12.14 and 3.14.7 |
| Chosen Python | **3.12.14** (`/opt/homebrew/bin/python3.12`) — newest version with broad wheel coverage for the ML/runtime libraries later phases need; 3.14 is too new for that ecosystem |
| uv | not installed → `python3.12 -m venv .venv` + pip 26.2.1 |
| SQLite (Python `sqlite3`) | 3.53.4; compile options include `ENABLE_FTS5`, `ENABLE_FTS3`, `ENABLE_RTREE`, `ENABLE_MATH_FUNCTIONS`, `DEFAULT_SYNCHRONOUS=2`, `THREADSAFE=1`; JSON1 built in (verified `json()` call) |
| SQLite CLI | 3.54.0 |
| FTS5 probe | `CREATE VIRTUAL TABLE t USING fts5(x)` succeeds; the core also re-checks FTS5 + JSON1 at every startup and refuses to start without them |

## Setup

```bash
# from the repository root
scripts/bootstrap.sh --dev --test-models   # cargo build --release, then .venv with core/engines[mlx,llama,dev]
# by hand: cd core && cargo build --release; /opt/homebrew/bin/python3.12 -m venv .venv
# CMAKE_ARGS="-DGGML_METAL=on" .venv/bin/pip install -e "core/engines[mlx,llama]"   # llama-cpp-python builds from source with Metal
# exact engine pins in core/engines/pyproject.toml (mlx 0.32.5, mlx-lm 0.32.2, llama-cpp-python 0.3.38)
```

## Commands

```bash
# Rust core (lai-core) and Python engines (lai_engines)
cd core && cargo test && cargo clippy --workspace             # all crates
(cd engines && ../../.venv/bin/python -m pytest -q)           # engine worker
target/release/lai-core serve                                 # run the core (foreground; SIGTERM/SIGINT to stop)
target/release/lai-core ping | health | backup | check-config
./scripts/export_schemas.sh                                   # regenerate schemas/ipc/v1 (from repo root)

# macOS app (SwiftPM, no Xcode project needed)
cd apps/macos && swift build && swift test
.build/debug/LocalAIAssistant                                 # menu bar app; launches ../../core/target/{release,debug}/lai-core if not running
                                                              # ⌃⌥Space chat panel, ⌃⌥D dashboard (changeable in Settings › Startup)

# models: put a .gguf file or an MLX folder in ~/Library/Application Support/LocalAIAssistant/models/
.venv/bin/python scripts/tiny_models.py /tmp/tiny            # tiny real test models (what the tests use)
```

Environment variables: `LAI_BASE_DIR` (data root, default `~/Library/Application Support/LocalAIAssistant`),
`LAI_CONFIG_FILE`, any setting as `LAI_<SECTION>__<FIELD>` (e.g. `LAI_LOGGING__LEVEL=DEBUG`),
`LAI_CORE_BINARY` / `LAI_REPO_ROOT` (app → core discovery), `LAI_ENGINE_PYTHON` (interpreter for the engine
workers; default `<repo>/.venv/bin/python`, else `python3`).
