# Phase 4 report: Browser Manager and native UI push channel

Phase 4 builds on Phase 3.5 (726f18a). The layer rules did not change. `test_import_layers` still checks them:
contracts import nothing; application and infrastructure import only contracts; bootstrap wires everything.
OS helpers in `platform/` are injected by bootstrap and not imported by infrastructure.

## Browser Manager

### Engine: Chromium over a CDP pipe, no Playwright package

The Python `playwright` package is not installed. Installing it is a download, and I have not done it.
Instead, the worker drives Chromium directly with the Chrome DevTools Protocol over `--remote-debugging-pipe`
(fd 3/4, NUL-terminated JSON). No port is opened, so the browser has no TCP debugging endpoint.

* **Which binary.** `find_chromium` looks for one in this order and never downloads anything:
  1. `browser.chromium_path` in the config file;
  2. the newest headless shell already in `~/Library/Caches/ms-playwright`;
  3. Chromium.app;
  4. Google Chrome.app.
* **What is found here.** On this Mac that is the cached `chrome-headless-shell` 153.
* **No browser found.** `browser.sessions` reports `available: false` and the browser tools fail with
  `BROWSER_UNAVAILABLE`.

### Process isolation

| | |
|---|---|
| Worker | `python -m lai_core.infrastructure.browser.worker`, started lazily on the first session and in its own process group (`start_new_session`). |
| Environment | Minimal: `PATH`, `HOME`, `TMPDIR`, with TMPDIR pointing into the profile. |
| Chromium flags | Chromium keeps its own sandbox (no `--no-sandbox`). Also set: `--disable-extensions`, `--disable-sync`, `--disable-background-networking`, `--disable-component-update`, `--use-mock-keychain`, `--password-store=basic`, `--deny-permission-prompts`. |
| Profile | A throw-away profile per worker under `run/browser/<uuid>` (0700), removed on exit. |
| Sessions | One `Target.createBrowserContext` per session, so cookies and storage are separate between sessions. |
| Downloads | Denied per context. |
| Service workers | Bypassed. |
| Popups | `window.open` and `target=_blank` targets are closed. |
| Dialogs | `alert` / `confirm` / `prompt` are dismissed. |
| Crash or kill | If the worker dies, Chromium sees its pipe close and exits. The host also `killpg`s the group. |
| Leftovers from a crashed core | The pgid file `run/browser-worker.pgid` is swept on the next start. It is killed only if the group leader's command line names our profile folder, so a reused pid is left alone. |

### Origin policy (`contracts/browser_policy.py`)

* **Schemes.** Only `http` and `https` are allowed. URLs with embedded credentials are refused.
* **Settings.** `browser.allowed_origins` and `browser.blocked_origins` take patterns: `example.com`,
  `*.example.com` (also matches the bare domain), `https://example.com`, `http://127.0.0.1:8080`.
  The core validates every entry, and the settings UI shows the core's error.
* **Private networks are blocked.** This covers localhost, `.local`, `.internal`, single-label hosts,
  RFC 1918, link-local, loopback and IPv4-mapped IPv6.
  * Exception: an allowlist entry that names the exact host (wildcards don't count), or a site approval for
    that exact origin.
* **Top-level navigation.**
  * Blocked list → **block**.
  * Allowlisted or approved by the user → **allow**.
  * Anything else → **ask**: an approval request with grant `origin:<origin>`, scope once / session /
    persistent.
* **Redirects.** Redirects go through the same check in the worker (`Fetch` interception), so a 302 to a
  private address is refused.
* **Sub-resources.** They may come from other origins, except blocked and private ones. `data:` and `blob:`
  are allowed.

### Ref-based DOM actions

The page is read and acted on only through scripts in a CDP **isolated world**. The page's own JavaScript
cannot see or tamper with those scripts.

* **Snapshot.** `browser_snapshot` returns the title, visible text and a list of interactive elements.
  * Each element has a numeric `ref`, role, accessible name and input type.
  * Values of password fields are never returned.
* **Actions.** The agent tools take a `ref`. They never take a selector or script, and there is no "evaluate
  JS" tool.
* **Stale refs.** Refs belong to one document. After navigation they are stale, and the action fails with
  `INVALID_ARGUMENTS`.
* **Clicking.** A click uses real input events at the element's centre. Before clicking, the worker checks that
  the element is not covered (clickjacking).
* **Frames.** Only the main frame is read. Iframe content is neither read nor acted on.

Tools (all capability `browser.automation`): `browser_open`, `browser_snapshot`, `browser_click`, `browser_type`,
`browser_select`, `browser_press` (fixed key list), `browser_scroll`, `browser_back`, `browser_upload`.

### Confirm tier for submissions, logins and uploads

Before every action the worker classifies it again from the live DOM, never from what the model said:

| Class | Examples | Approval |
|---|---|---|
| read / interact | scroll, typing into a search box, a button with no form | none (task taint still gates side-effect tools) |
| navigate | link to another origin | the origin policy above |
| **submit** | submit button, Enter in a form field, GET or POST forms | **`confirm: true`, once, every time** |
| **login** | typing into a password field, submitting a form with one | **`confirm: true`, once, every time** |
| **upload** | `browser_upload` | **`confirm: true`, once, every time** |

* **Approval binds the class.** The approval is bound to the class it was given for. If the page changes so the
  same action becomes a different class (for example submit becomes login), the worker refuses with
  `NEEDS_CONFIRM`.
* **Script-made writes.** Without an approved submit or login, the worker blocks POST, PUT, PATCH and DELETE
  requests, including `fetch` and XHR made by page scripts after a click. Such a click is then escalated to
  submit and needs confirmation. A "Buy now" button that sends data from JavaScript cannot go through on a
  plain click approval.
* **Uploads.** Uploads only take a plain file name in `<base>/data/uploads/`. Absolute paths, `..`, hidden
  files, symlinks and files over `max_upload_bytes` (50 MB) are refused.

### Fetched content is untrusted

Every browser tool result is marked `untrusted`, so the agent task becomes **tainted**.

* After that, side-effect tools need approval. For example, a page saying "call memory_remember" cannot make
  the agent write memory.
* The content is archived with trust `untrusted` and shown to the model only as data inside the observation
  envelope.
* Notification text is cleaned of control and direction-override characters before it is shown.

### Memory, apart from the 15 GB model cap

* **Measured separately.** The browser's process group is measured on its own (`phys_footprint` of every
  process in the group).
* **Own limit.** It is checked against `browser.memory_limit_mb` (default 2048, range 256–8192) and never
  counts toward the model budget (`counts_toward_model_budget: false`).
* **Over the limit.** Housekeeping, which runs every 15 s, closes the least recently used sessions, then stops
  the worker.
* **Idle sessions.** These close after `browser.idle_close_seconds`.
* **Session cap.** Sessions are capped by `browser.max_sessions`. A new session closes the least recently used
  idle one.
* **Task end.** A task's session closes when the task ends. The worker stops when the last session closes.

### IPC

* `browser.sessions` → `browser.sessions_result {status}`: enabled, available, backend, executable, worker pid,
  sessions (url, title, owner, task, approved origins, last used) and memory.
* `browser.close_session {session_id}` → `browser.session_closed {session_id, closed}`.
* New error codes: `BROWSER_UNAVAILABLE`, `BROWSER_ERROR`.

## Native UI push channel

### Outbox: migration 0005 `ui_notifications`

* **Rows.** Each row stores seq, uid, kind, level, title, body, approval id, task id, confirm, created/expires,
  delivered and acked times.
* **Immutable content.** A trigger refuses changes to the content columns. Only `delivered_at`, `acked_at` and
  `attempts` change.
* **TTL.** A notification is replayed for **600 s** (`expires_at`). Rows are purged a day later.
* **No secrets.** Titles and bodies are short summaries. Typed passwords are never in previews.

### Protocol

* `ui.subscribe {after_seq}` → `ui.subscribed {last_seq, notifications, disconnect_grace_seconds}`.
  * It subscribes the connection and replays unacknowledged, unexpired notifications after `after_seq`.
  * Live notifications then arrive as `ui.notification {notification}` events tagged with the subscribe
    request's id.
* `ui.ack {seqs}` → `ui.acked {acked}`.
* Each notification carries `show_system_notification`, the `ui.show_notifications` setting at send time.

### Producers

| Kind | When |
|---|---|
| `approval_required` | An approval starts waiting (title "Confirmation needed" for the confirm tier). Acknowledged automatically when it is resolved. |
| `approval_resolved` | It was allowed, denied, timed out, or denied because no UI was connected. |
| `task_update` | An agent task finished, failed, was cancelled or interrupted, or is waiting for approval. Each state is sent once. |
| `browser` | A session was closed for idleness or memory. |

### Approvals are denied when no UI is connected

* **Grace period.** If no UI is subscribed for `ui.approval_disconnect_grace_seconds` (default 15, range 0–600),
  every pending approval is denied with "no UI connected to approve it". The timer runs at core start and after
  the last UI disconnects.
* **While no UI is connected.** New approvals are then denied at once, instead of making the task wait for the
  120 s approval timeout.
* **When a UI subscribes again.** Approvals are shown normally again.

### macOS app

* **Subscription.** `CoreConnection` subscribes after every (re)connect and remembers the highest seq it has
  seen. It publishes replayed and live notifications on `uiNotifications()`.
* **Handling.** `AppState` handles each notification once (deduped by seq):
  1. It keeps the last 50 in a dashboard card.
  2. It refreshes what the notification is about: dashboard and approvals, agent tasks, or browser.
  3. It posts a macOS notification through the injectable `UserNotifier` when `show_system_notification` is
     true and the notification has not expired.
  4. It sends `ui.ack`.
* **Real notifier.** `SystemUserNotifier` uses `UNUserNotificationCenter`, and only when the app runs from a
  bundle. Under `swift run` or tests there is no notifier.
* **Dashboard.** A new Browser card shows the sessions with Close buttons, and browser memory against its own
  limit, separate from the model memory card.
* **Settings, Permissions tab.**
  * The grace period;
  * browser on/off, max sessions, memory limit, idle close;
  * editable allowed and blocked site lists.

## Tests

* **Python.** 297 passed, 1 skipped (the real-model test needs `LAI_REAL_MODEL=1`). `mypy src tests` is clean.
  * `tests/unit/test_browser_policy.py`: origin normalization, patterns, private hosts, policy decisions, and
    settings validation.
  * `tests/integration/test_phase4_browser.py`: 15 tests against real headless Chromium and a local web server
    on 127.0.0.1.
    * Untrusted content taints the task and blocks a prompt-injected `memory_remember`.
    * Passwords are hidden.
    * A denied submit sends no POST, while a confirmed one sends exactly one. Enter in a form and GET forms are
      submissions too.
    * Login needs confirmation.
    * A script `fetch` POST is stopped and then needs approval.
    * Uploads come only from the uploads folder, with symlink and traversal refused.
    * An approval for one class does not cover another.
    * Blocked, private and redirect targets are refused.
    * Popups, dialogs, downloads and covered elements are handled.
    * Stale refs fail.
    * Memory is measured apart from the model budget and the limit is enforced.
    * Sessions are isolated, and the LRU session closes first.
    * A worker crash leaves no Chromium.
    * A stale group from a crashed core is swept.
    * Core shutdown through `CoreApplication.stop()` leaves **zero Chromium processes**, no pgid file and no
      profile.
  * `tests/integration/test_phase4_notifications.py` covers:
    * subscribe, live push, ack and replay after reconnect;
    * after_seq;
    * the show flag;
    * TTL;
    * immutable rows;
    * banner text cleaning;
    * auto-deny after the grace period, then immediate deny;
    * approvals coming back when a UI subscribes again.
  * The browser and notification suites were run three times in a row: 18/18 each time, with
    `ps` showing no `chrome-headless-shell` left.
* **Swift (`swift test`).** 59 tests pass.
  * Phase 4 payloads and events decode and round-trip, including all committed examples.
  * Against a live core: a task update is pushed, posted to the (recording) notifier and acknowledged, so it
    is not replayed. Duplicates are handled once. With `ui.show_notifications` off, nothing is posted.
  * Browser status reports separate memory. Bad origin patterns are refused.
  * Expired and quiet notifications are not posted.

## Known limits

* **No Playwright package.** Installing it would be a download, so the CDP-pipe worker is used instead. It
  needs a Chromium already on this Mac.
* **Main frame only.** Cross-origin iframes (embedded sign-in, payment widgets) cannot be read or used.
* **No real-model run.** The agent was not run with the real model against live websites. The tests use a
  local test server only, so nothing left this machine.

## Later update

See [IMPROVEMENTS_REPORT.md](IMPROVEMENTS_REPORT.md) for the follow-up work on this phase (pacing, agent screen context, downloads, GPU, seed).
