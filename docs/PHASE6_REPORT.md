# Phase 6 report: Account Hub and permissions

Phase 6 is Rust-only, like Phase 5. It adds the crate `lai-infra-accounts` (depends on `lai-contracts` only;
`core/CONVENTIONS.md`, checked by `import_layers`) and Keychain operations in `LAINativeHelper`.

## Pieces

| Piece | Where | Role |
|---|---|---|
| Contracts | `lai-contracts` `components/accounts.rs`, `ipc_payloads.rs`, `config.rs` | `Secret` (never serialized, `Debug` shows `***`), `AccountRecord` / `AccountInfo` (no token field), scopes, traits for the Keychain, store, OAuth, loopback and Google APIs; `accounts.*` payloads; `[accounts]` config |
| Database | `lai-infra-db` `migrations/0006_accounts.sql`, `account_store.rs` | table `accounts`: id, email, scopes, Keychain service name, status. No token column; `CHECK`s refuse values that look like Google tokens |
| OAuth and Google | `lai-infra-accounts` | PKCE S256 consent URL, code exchange, refresh, revoke, user info; loopback listener on `127.0.0.1:<random port>`; Gmail and Calendar REST |
| Keychain host | `lai-infra-screen` `keychain.rs` | `NativeKeychain`: its own helper process, started on use, stopped after 30 s idle; refuses services outside `com.localaiassistant.accounts.` before sending |
| Account service | `lai-application` `account_service.rs` | link / unlink / refresh, the access token cache, 401 retry, write gating, audit |
| Agent tools | `lai-agent` `account_tools.rs` | `gmail_search`, `gmail_read`, `calendar_list_events`, `gmail_send`, `calendar_create_event` |
| IPC handlers | `lai-agent` `phase6_handlers.rs` | `accounts.list`, `accounts.begin_link`, `accounts.complete_link`, `accounts.unlink`, `accounts.refresh` |
| Wiring | `lai-core` `app.rs`, `adapters.rs` | components `keychain` and `accounts` (after `screen`), tools registered |
| Native helper | `apps/macos` `KeychainStore.swift`, `HelperServer.swift` | `keychain_set`, `keychain_get`, `keychain_delete` (generic passwords, this device only, not synchronised) |
| App | `Phase6Protocol.swift`, `AppState+Phase6.swift`, `SettingsView.swift` | Accounts tab: link in the browser, list, refresh, unlink, read-only switch, send approval shown as always on |

## Where tokens live

| Token | Kept in | Never in |
|---|---|---|
| Refresh token | macOS Keychain, service `com.localaiassistant.accounts.<account id>`, item `refresh_token` | SQLite, files, logs, audit, IPC payloads, agent prompts |
| Access token | the core's memory (per account, dropped on unlink, refusal and core stop) | everywhere else |
| PKCE verifier, state | the core's memory, for one pending link (10 minutes) | everywhere else |

The core reaches the Keychain only through the helper. The helper refuses any service outside the prefix, so a
bug in the core cannot read other apps' items. Requests to the helper are not logged; its log has op names only.

## Link flow

1. `accounts.begin_link {provider: "google"}`: the core binds `127.0.0.1:0`, makes a PKCE verifier (48 random
   bytes) and state, and answers with the consent URL (`code_challenge_method=S256`, `access_type=offline`,
   `prompt=consent`), the redirect URI and the scopes.
2. The app opens the URL in the browser (only `https://accounts.google.com` or a local test endpoint).
3. `accounts.complete_link {link_id}` waits for the redirect up to the request's timeout. A timeout keeps the
   link, so the app asks again (60 s rounds) until the 10 minutes run out. A wrong `state` or a denied consent
   ends the link.
4. The core exchanges the code with the verifier, requires a refresh token, reads the email, writes the refresh
   token to the Keychain first, then the row. Linking the same email again reuses the account.

Google needs a **desktop app OAuth client**. Put its id in the core's `config.toml`:

```toml
[accounts]
google_client_id = "1234-abc.apps.googleusercontent.com"
# google_client_secret = "..."   # only if your client type has one
```

## Scopes and settings

* `accounts.read_only` (default on): links ask for `openid`, `email`, `gmail.readonly`,
  `calendar.events.readonly`. Writes are refused. Off: links ask for `gmail.readonly`, `gmail.send`,
  `calendar.events`. An account linked while read-only must be linked again to get write scopes.
* `accounts.require_send_approval` is **always on**. The spec asks for a fresh confirmed approval for every send,
  so turning it off would mean nothing. `settings.update` refuses `false` (`PERMISSION_DENIED`), and an older
  stored `false` reads as `true`. The app shows it locked on.

## Tools and approvals

| Tool | Approval | Result |
|---|---|---|
| `gmail_search`, `gmail_read` | `mail.read` for `google:<email>` (once, session or always) | untrusted: the task becomes tainted |
| `calendar_list_events` | `calendar.read` for `google:<email>` | untrusted |
| `gmail_send` | `mail.send`, **confirm tier**: one action, `confirm=true` in `approvals.decide`, never covered by a grant; the preview shows from, to, subject and body | trusted |
| `calendar_create_event` | `calendar.write`, confirm tier; preview shows the event | trusted |

Taint to approval: once a task has read mail or events, every later tool with a side effect needs the user's
approval too (the registry's rule from Phase 3). Writes are refused **before** any question while read-only is
on, the scopes are missing, a recipient is not one plain address, or a time has no offset. The send path also
refuses header injection (CR/LF) and builds the RFC 2822 message itself.

## Refresh and unlink

* An access token is refreshed a minute before it expires, and once more when Google answers 401 (then the
  call is retried once). A rotated refresh token replaces the Keychain item.
* `invalid_grant` (revoked or expired at Google) marks the account `needs_relink`, drops the cached token, and the
  tools refuse it until it is linked again.
* `accounts.unlink` revokes the token at Google (best effort), deletes the account's Keychain items, the row, the
  cached token and every permission grant with resource `google:<email>`. If the Keychain cannot delete, the row
  stays with `last_error`, so the user can try again.

## Verification

* **Rust (Linux):** `cargo test --workspace`: 530 passed, 0 failed, 3 ignored (491 before Phase 6).
  * `lai-infra-accounts/tests/google.rs` (4) against a local stand-in for Google (`tests/fake_google`): PKCE
    S256 checked by the stand-in, loopback redirect, refresh, revoke then `invalid_grant`, wrong verifier refused,
    loopback timeout keeps listening, denial, Gmail search / read / send (raw RFC 2822 checked) and Calendar
    list / create, 401 reason. Unit tests: header injection, HTML to text, message ids.
  * `lai-infra-screen` Keychain (3): per-account items, delete by service, nothing secret in the helper log,
    foreign services refused by the host (no helper started) **and** by the helper itself, idle stop and restart.
  * `lai-application/tests/test_accounts.rs` (14): Keychain-only refresh token (not in the row, IPC list, audit),
    state mismatch, consent denied, expired link, no refresh token, relink reuse, refresh before expiry, 401
    refresh-and-retry once, rotation, `needs_relink`, missing Keychain item, read-only and scope gating,
    `require_send_approval` cannot be turned off, unlink cleanup, failed Keychain delete keeps the row, stop
    forgets tokens.
  * `lai-agent/tests/test_account_tools.rs` (5): with the agent loop, a side-effect tool runs freely, then after
    `gmail_read` (untrusted mail with an injected instruction) the same tool needs approval, and `gmail_send`
    needs a confirmed approval (`confirm=false` and session scope are refused); no grant covers a second send;
    a denied send sends nothing; read-only, missing scopes and bad arguments refuse before asking; the session
    grant for reads, removed by unlink.
  * `lai-core/tests/e2e_accounts.rs` (1): the real core over the real socket, with the stand-in for Google and a
    helper process for the Keychain: list, begin, browser redirect to the real loopback listener, complete,
    refresh, `require_send_approval` refused, **no token in any IPC answer or any file under the core's base dir**
    (database, WAL, logs), unlink (revoked at Google, Keychain empty, row gone), audit present, no helper left
    after the core stops.
  * `export-schemas --check`: 117 files, 114 examples validate and round-trip.
  * `cargo check --target aarch64-apple-darwin` passes for the crates without C code. `lai-infra-accounts`
    (`ring` via rustls) and `lai-infra-db` (bundled SQLite) need a C compiler for the target, so they build on
    the Mac, not on this Linux machine.
* **Swift (written, not run here):** `KeychainTests` (prefix refusal, per-account items, a real round trip
  through the macOS Keychain with test services that are deleted afterwards), `Phase6EndToEndTests` (the app
  against a live core: list without a client id, link refused before a page opens, send approval locked on,
  read-only both ways), the URL check, and the wire examples through the existing round-trip tests
  (`Phase6Requests.all`).

## Not verified here

The Swift build and tests, the real Keychain (data protection keychain needs a signed app with a keychain
access group; an unsigned helper falls back to the login keychain, where the item's access list trusts only the
helper executable), and a real Google sign-in. On the Mac:

```bash
cd core && cargo build --release && cargo test --workspace && cd ..
cd apps/macos && swift build && swift test
```

Then set `google_client_id`, link an account in Settings > Accounts and try a mail search from an agent task.

## Known limits

* One provider (Google) and the primary calendar only. Mail is sent as plain text without attachments.
* The database gets migration 0006 (`accounts`). The Python core does not know it; a database opened by this
  core is no longer for the Python core.
* An access token is lost when the core restarts; the next use refreshes it from the Keychain.
* Rebuilding the helper changes its code signature; macOS may then ask once before the login keychain item can
  be read again.
