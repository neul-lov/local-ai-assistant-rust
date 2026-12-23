# Setup

Two ways to run Local AI Assistant on a Mac (macOS 14 or newer, Apple silicon recommended):

| | Development mode | Packaged mode |
|---|---|---|
| Built with | `scripts/bootstrap.sh`, `swift build` | `scripts/build_app.sh --dmg` |
| Who starts the core | the app (`lai-core serve`), stopped when the app quits | launchd, through the LaunchAgent `com.localaiassistant.core` |
| Core keeps running with the app closed | no | yes (agent tasks, schedules, reminders) |
| Engines (Python) | `<repo>/.venv` | `LocalAIAssistant.app/Contents/Resources/engines/venv` |
| Choose with | default for `swift run` / Xcode | default for an `.app` that ships `lai-core` and the LaunchAgent plist |

`LAI_LAUNCH_MODE=app` or `LAI_LAUNCH_MODE=launchagent` in the app's environment forces a mode.

Both use the same data folder, `~/Library/Application Support/LocalAIAssistant` (`$LAI_BASE_DIR` to change
it): `data/lai.sqlite3`, `backups/`, `logs/core.log`, `models/`, `run/core.sock` and `run/core.token`.
Only one core runs per data folder (an instance lock); a second one exits with status 3.

## Development mode

Needs a Rust toolchain (1.80 or newer), Python 3.12 or newer and Xcode (Swift 6).

```bash
scripts/bootstrap.sh --dev --test-models   # release core, .venv with the engines (mlx, llama), pytest, tiny-model writers
cd apps/macos && swift build && .build/debug/LocalAIAssistant
```

The app finds the core through `$LAI_CORE_BINARY`, else a checkout above the app executable or at
`$LAI_REPO_ROOT` (`core/target/release/lai-core`, else `core/target/debug/lai-core`). It launches it if
nothing answers on the socket and stops it with SIGTERM when it quits.

## Packaged mode

```bash
scripts/build_app.sh --dmg                     # dist/LocalAIAssistant.app and dist/LocalAIAssistant-<version>.dmg
scripts/build_app.sh --dmg --sign "Developer ID Application: …"   # signed with your identity (hardened runtime)
```

The bundle holds the app, `lai-core`, `LAINativeHelper`, the engines' sources and a Python environment
built on this Mac (`--no-venv` leaves it out; the core then uses `$LAI_ENGINE_PYTHON` or `python3` from
`PATH`). Ad hoc signing (the default) is fine for your own Mac; another Mac needs a Developer ID signature
and notarization.

Install: open the DMG, drag the app to Applications, start it. On first start the app registers the
LaunchAgent (`SMAppService.agent`); macOS may ask you to allow it in **System Settings › General › Login
Items** ("Allow in the Background"). From then on launchd starts the core at login, restarts it after a
crash (not after a clean stop), and the app only connects to it.

To stop the core for good: turn LocalAIAssistant off in Login Items (launchd sends SIGTERM; in-flight agent
tasks become resumable), or run `launchctl bootout gui/$(id -u)/com.localaiassistant.core`.

## Permissions

| Permission | Needed for | Asked by |
|---|---|---|
| Screen Recording | screen capture (Settings › Screen privacy, off by default) | `LAINativeHelper`, the first capture |
| Accessibility (macOS 27.3 and later: System & App Protection Override) | blacking out password fields in captures; operating app windows; idle detection for automation | `LAINativeHelper` |
| Automation (Apple Events) | `create_note` in Notes; `open_app` | per target app, on first use |
| Keychain | linked Google accounts (tokens live only in the Keychain) | `LAINativeHelper` |
| Login Items | packaged mode: the core's LaunchAgent | the app, on first start |

In packaged mode the core (and the helper it starts) run under launchd, attributed to the app through
`AssociatedBundleIdentifiers`; grant the permissions to **Local AI Assistant** and restart the core
(Login Items off and on, or `launchctl kickstart -k gui/$(id -u)/com.localaiassistant.core`).

## Models

Put models in `models/` inside the data folder: a `.gguf` file, or an MLX model folder. Embedding models
(Phase 8.5, optional) go in `models/embeddings/`. The model memory budget is capped at 15 GB whatever
the settings say.

Settings › Model has two choices for local models: a large one for private requests and for when the cloud
does not answer, and optionally a tiny one (at most 1.2 GB, e.g. Qwen3.5-0.8B Q4 GGUF) that sorts requests and
names chats. Both are loaded only when needed.

## Cloud model (optional)

Settings › Model › Cloud model: choose Groq, OpenRouter, Google Gemini or another OpenAI-compatible server,
make a key on the provider's page and save it there. It goes to the Keychain only. Without a key every answer
comes from this Mac. Anything about the screen, accounts, passwords, mail or calendar stays on this Mac in
every mode; "Only models on this Mac" turns the cloud off altogether.

## Google accounts (optional)

Linking a Google account needs a Google Cloud "Desktop app" OAuth client id in `config.toml` in the data
folder:

```toml
[accounts]
google_client_id = "…apps.googleusercontent.com"
```

## Checking an installation

```bash
scripts/verify.sh                 # everything this machine can check (see docs/PHASE9_REPORT.md)
scripts/verify.sh --soak --app    # plus the leak audits and the app bundle / DMG
core/target/release/lai-core health          # a running core's component health
```

## Free web search with SearXNG (no API key)

Without a Brave key or a SearXNG address the app searches Wikipedia only, which misses recent
events. A [SearXNG](https://github.com/searxng/searxng) instance on this Mac searches the web for free:

1. Clone it, make a Python 3.12 environment next to it and install its `requirements.txt`.
2. Give it a `settings.yml` with `use_default_settings: true`, `search.formats: [html, json]` (the app
   needs `json`), `server.bind_address: "127.0.0.1"`, `server.limiter: false` and a random
   `server.secret_key`; point `SEARXNG_SETTINGS_PATH` at it and run `python -m searx.webapp`.
3. Enter `http://127.0.0.1:8888/` in Settings › Tools › Web search.

Queries still go to the search engines SearXNG asks, and those may refuse it for a while.
