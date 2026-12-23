# Troubleshooting

Start with the facts the core keeps: `~/Library/Application Support/LocalAIAssistant/logs/core.log`
(JSON lines, one event per line, secrets redacted), `lai-core health` and the dashboard's health list.

| Symptom | Likely cause | What to do |
|---|---|---|
| App shows "Reconnecting" forever (development) | no core binary found, or it exits at start | build it (`scripts/bootstrap.sh`), or set `LAI_CORE_BINARY`; run `lai-core serve` in a terminal to see the error |
| App shows "allow LocalAIAssistant in … Login Items" | packaged mode: the LaunchAgent waits for approval | System Settings › General › Login Items › allow Local AI Assistant |
| App shows "LaunchAgent is missing from the app bundle" | an incomplete or hand-copied bundle | rebuild with `scripts/build_app.sh` and reinstall |
| `lai-core serve` exits with status 3 | another core holds the instance lock for this data folder | `lai-core ping` to find it; quit the other app or `launchctl bootout gui/$(id -u)/com.localaiassistant.core` |
| launchd restarts the core every 10 s | the core exits with an error (status 2: bad `config.toml`; 3: lock held) | `lai-core check-config`; stop the other core; see `core.log` |
| Status 2 at start | invalid `config.toml` or `LAI_*` override | `lai-core check-config` prints the problem |
| `MEMORY_CAP_EXCEEDED` when loading a model | the model, its context and the engine overhead do not fit the 15 GB budget (or a lower setting) | a smaller quantization, a shorter context, or unload the other model; the embedding worker gives way by itself |
| "this request is private and stays on this Mac, but no local model is set up" | the message is about the screen, an account or a password, or the chat has a lock, and there is no local model | choose one in Settings › Model, or start a new chat for something else |
| The chat shows "Answered on this Mac" though a cloud model is set up | offline, the free limit is used up, or the key was refused; the tooltip says which | wait (Settings › Model shows the state), or change the provider, model or key |
| A model loaded from the menu is gone after a while | `routing.loaded_idle_minutes` unloads it when it is not used | set it to 0 to keep it |
| Chats get no title | no tiny model is chosen | Settings › Model › Small model |
| Answers get slower, background work pauses | the Resource Governor lowered the level (heat, memory, low battery) | dashboard › Resources shows the level and why; it returns to normal after 5 calm samples, and after 5 failed samples in a row |
| Model load fails with a Python error | engines environment missing packages | development: `scripts/bootstrap.sh`; packaged: rebuild without `--no-venv`; or set `LAI_ENGINE_PYTHON` |
| Screen capture says permission denied | Screen Recording not granted to the app that runs the core | grant it, then restart the core (see SETUP, Permissions) |
| Password fields are not blacked out / capture refuses | Accessibility not granted while `screen.redact_secure_fields` is on | grant Accessibility, or turn the redaction setting off knowingly |
| An app is missing from captures or cannot be operated (macOS 27.3 and later) | it is not among the apps chosen under System & App Protection Override; with redaction on, apps that may not be read are left out | add it there with "Always" |
| `run_shortcut` / `create_note` waits | it needs your confirmation every time (irreversible side effect) | approve it in the dashboard; nothing runs without it |
| Agent task shows `interrupted` | the core stopped (crash, logout, update) while it ran | resume it from the dashboard; steps whose outcome is unknown are marked as such |
| "the database was restored from a backup" (audit `storage.recovered`) | the database file was corrupt at start | the newest valid backup was restored and the bad file quarantined in `quarantine/`; work after that backup is gone |
| Browser tool refuses a site | origin not on the allow list, or a blocked scheme | Settings › Browser › allowed origins |
| Browser session refused with "sessions are already in use" | the session limit is reached by running agent tasks (lower under pressure) | wait for a task to finish, or raise `browser.max_sessions` |
| Google account linking fails at once | no `google_client_id` configured | see SETUP, Google accounts |

## Collecting a report

```bash
scripts/verify.sh --keep-going          # writes dist/verify-<time>.log
lai-core health > health.json
tail -n 500 ~/Library/Application\ Support/LocalAIAssistant/logs/core.log > core-tail.log
```

The log never contains tokens, passwords or message bodies of linked accounts; still read it before
sharing it, since it can contain file names and chat session titles.

## Resetting

* Quit the app, stop the core (Login Items off in packaged mode), then move the data folder away. The next
  start creates a fresh one. Linked accounts' Keychain items (`com.localaiassistant.accounts.*`) are
  removed by unlinking first, or by hand in Keychain Access.
* `lai-core backup` (or Settings › Storage) makes a backup at any time; backups live in `backups/`.
