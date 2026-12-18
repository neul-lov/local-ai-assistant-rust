# Phase 1 report — Local AI Assistant foundation

Status: **complete**. All automated checks pass (actual output below). Committed locally only; no remote.

## 1. Environment findings

See [ENVIRONMENT.md](ENVIRONMENT.md). Summary: macOS 27.2.1 on Apple M5 / 24 GiB; Xcode 27.3 with Swift 6.4.4
(XCTest + swift-testing available, so Swift tests run); Python 3.12.14 chosen (system 3.9.6 too old, 3.14
too new for the ML ecosystem); uv absent → venv + pip with exact pins; SQLite 3.53.4 with FTS5 and JSON1.

## 2. Created files

```
  .gitignore
  apps/macos/.gitignore
  apps/macos/Package.swift
  apps/macos/Sources/LAICoreClient/CoreClient.swift
  apps/macos/Sources/LAICoreClient/CoreClientError.swift
  apps/macos/Sources/LAICoreClient/CoreLauncher.swift
  apps/macos/Sources/LAICoreClient/CorePaths.swift
  apps/macos/Sources/LAICoreClient/Framing.swift
  apps/macos/Sources/LAICoreClient/TokenFile.swift
  apps/macos/Sources/LAICoreClient/UnixSocket.swift
  apps/macos/Sources/LAICoreClient/WireProtocol.swift
  apps/macos/Sources/LocalAIAssistant/AssistantModel.swift
  apps/macos/Sources/LocalAIAssistant/LocalAIAssistantApp.swift
  apps/macos/Tests/LAICoreClientTests/CoreEndToEndTests.swift
  apps/macos/Tests/LAICoreClientTests/TestSupport.swift
  apps/macos/Tests/LAICoreClientTests/TransportTests.swift
  apps/macos/Tests/LAICoreClientTests/WireProtocolTests.swift
  core/pyproject.toml
  core/requirements.lock
  core/src/lai_core/__init__.py
  core/src/lai_core/__main__.py
  core/src/lai_core/application/__init__.py
  core/src/lai_core/application/dispatcher.py
  core/src/lai_core/application/handlers.py
  core/src/lai_core/application/lifecycle.py
  core/src/lai_core/bootstrap/__init__.py
  core/src/lai_core/bootstrap/app.py
  core/src/lai_core/bootstrap/cli.py
  core/src/lai_core/bootstrap/schema_export.py
  core/src/lai_core/contracts/__init__.py
  core/src/lai_core/contracts/audit.py
  core/src/lai_core/contracts/base.py
  core/src/lai_core/contracts/components/__init__.py
  core/src/lai_core/contracts/components/accounts.py
  core/src/lai_core/contracts/components/agent_core.py
  core/src/lai_core/contracts/components/browser.py
  core/src/lai_core/contracts/components/memory.py
  core/src/lai_core/contracts/components/model_runtime.py
  core/src/lai_core/contracts/components/native_ui.py
  core/src/lai_core/contracts/components/permissions.py
  core/src/lai_core/contracts/components/resources.py
  core/src/lai_core/contracts/components/scheduler.py
  core/src/lai_core/contracts/components/screen.py
  core/src/lai_core/contracts/config.py
  core/src/lai_core/contracts/correlation.py
  core/src/lai_core/contracts/dispatch.py
  core/src/lai_core/contracts/errors.py
  core/src/lai_core/contracts/ipc.py
  core/src/lai_core/contracts/lifecycle.py
  core/src/lai_core/contracts/security.py
  core/src/lai_core/contracts/settings.py
  core/src/lai_core/contracts/storage.py
  core/src/lai_core/contracts/version.py
  core/src/lai_core/infrastructure/__init__.py
  core/src/lai_core/infrastructure/config.py
  core/src/lai_core/infrastructure/db/__init__.py
  core/src/lai_core/infrastructure/db/connection.py
  core/src/lai_core/infrastructure/db/database.py
  core/src/lai_core/infrastructure/db/maintenance.py
  core/src/lai_core/infrastructure/db/migrations/0001_foundation.sql
  core/src/lai_core/infrastructure/db/migrations/0002_memory_fts.sql
  core/src/lai_core/infrastructure/db/migrations/__init__.py
  core/src/lai_core/infrastructure/db/migrations_runner.py
  core/src/lai_core/infrastructure/db/repositories.py
  core/src/lai_core/infrastructure/ipc/__init__.py
  core/src/lai_core/infrastructure/ipc/auth_token.py
  core/src/lai_core/infrastructure/ipc/client.py
  core/src/lai_core/infrastructure/ipc/codec.py
  core/src/lai_core/infrastructure/ipc/framing.py
  core/src/lai_core/infrastructure/ipc/server.py
  core/src/lai_core/infrastructure/logging.py
  core/src/lai_core/platform/__init__.py
  core/src/lai_core/platform/darwin.py
  core/src/lai_core/platform/instance_lock.py
  core/src/lai_core/platform/paths.py
  core/src/lai_core/platform/peercred.py
  core/src/lai_core/py.typed
  core/tests/__init__.py
  core/tests/conftest.py
  core/tests/integration/__init__.py
  core/tests/integration/test_ipc_server.py
  core/tests/integration/test_process_lifecycle.py
  core/tests/unit/__init__.py
  core/tests/unit/test_auth_token.py
  core/tests/unit/test_config.py
  core/tests/unit/test_database.py
  core/tests/unit/test_framing.py
  core/tests/unit/test_import_layers.py
  core/tests/unit/test_ipc_codec.py
  core/tests/unit/test_lifecycle.py
  core/tests/unit/test_logging.py
  core/tests/unit/test_migrations.py
  core/tests/unit/test_peercred.py
  core/tests/unit/test_schema_export.py
  schemas/ipc/v1/client_message.schema.json
  schemas/ipc/v1/error_codes.schema.json
  schemas/ipc/v1/examples/auth.hello.json
  schemas/ipc/v1/examples/auth.ok.json
  schemas/ipc/v1/examples/error.json
  schemas/ipc/v1/examples/request.cancel.json
  schemas/ipc/v1/examples/request.cancel_ack.json
  schemas/ipc/v1/examples/storage.backup.json
  schemas/ipc/v1/examples/storage.backup_result.json
  schemas/ipc/v1/examples/system.health.json
  schemas/ipc/v1/examples/system.health_report.json
  schemas/ipc/v1/examples/system.ping.json
  schemas/ipc/v1/examples/system.pong.json
  schemas/ipc/v1/server_message.schema.json
  scripts/export_schemas.sh
  docs/ENVIRONMENT.md, docs/ARCHITECTURE.md, docs/PHASE1_REPORT.md, README.md
```

Architecture, layer rules and component interfaces: [ARCHITECTURE.md](ARCHITECTURE.md).

## 3. IPC

**Transport.** `AF_UNIX` stream socket at `<base>/run/core.sock` (socket 0600 created under umask 0177,
directory 0700 verified owned by the user and not a symlink; socket path length checked ≤ 103 bytes). Never
TCP. A stale socket is probed and replaced; a non-socket file at the path is refused. One core per user is
enforced with `flock` on `run/core.lock`.

**Authentication (both required).**
1. Peer credentials: server calls `getpeereid` (+ `LOCAL_PEERPID` for audit) and drops any peer whose UID ≠
   the core's effective UID (`PEER_REJECTED`). The Swift and Python clients do the same check on the server
   *before* sending the token.
2. Per-launch token: 32 random bytes (`secrets.token_urlsafe`), written atomically to `run/core.token` (0600),
   deleted on shutdown, compared with `hmac.compare_digest`. The first frame must be `auth.hello` within
   `handshake_timeout_ms` (5 s); anything else → `AUTH_REQUIRED`, wrong token → `AUTH_FAILED`, connection
   closed, event audited. The token is never written to SQLite, backups or logs (tests assert all three).

**Framing.** `uint32` big-endian length + UTF-8 JSON object. Max frame 1 MiB (configurable 4 KiB–16 MiB,
announced in `auth.ok`). Zero-length / oversized frames → `BAD_FRAME` / `FRAME_TOO_LARGE`, connection closed.

**Envelope (protocol version 1)** — strict, `additionalProperties: false` at every level:

| Field | Type | Notes |
|---|---|---|
| `protocol_version` | const `1` | other values → `UNSUPPORTED_PROTOCOL_VERSION` |
| `type` | string discriminator | unknown → `UNKNOWN_MESSAGE_TYPE` |
| `request_id` | UUID | client-chosen; responses echo it; duplicates in flight → `DUPLICATE_REQUEST_ID` |
| `timestamp` | RFC 3339 with timezone | naive timestamps rejected |
| `timeout_ms` | int 1–600000 or null (requests only) | null → server default 30 s; > server max (300 s) → `VALIDATION_FAILED` |
| `payload` | object, schema per type | |

| Client → core | Payload | Core → client |
|---|---|---|
| `auth.hello` | `token`, `client_name`, `client_version` | `auth.ok`: `session_id`, `server_version`, `protocol_version`, `max_frame_bytes`, `default_timeout_ms`, `max_timeout_ms` |
| `system.ping` | `nonce?` | `system.pong`: `nonce`, `server_time` |
| `system.health` | `{}` | `system.health_report`: `status` (ok/degraded/failing), `uptime_seconds`, `server_version`, `components[]` (`name`, `state`, `healthy`, `detail`) |
| `request.cancel` | `target_request_id` | `request.cancel_ack`: `target_request_id`, `cancelled`; the cancelled request itself answers `error/CANCELLED` |
| `storage.backup` | `{}` | `storage.backup_result`: `backup_file`, `size_bytes`, `created_at` |
| — | — | `error`: `code`, `message`, `retryable`, `details` (any request may get this) |

**Error codes** (`retryable` = TIMEOUT, RESOURCE_EXHAUSTED, SHUTTING_DOWN): BAD_FRAME, FRAME_TOO_LARGE,
UNSUPPORTED_PROTOCOL_VERSION, VALIDATION_FAILED, UNKNOWN_MESSAGE_TYPE, PROTOCOL_VIOLATION,
DUPLICATE_REQUEST_ID, AUTH_REQUIRED, AUTH_FAILED, PEER_REJECTED, TIMEOUT, CANCELLED, RESOURCE_EXHAUSTED,
SHUTTING_DOWN, NOT_FOUND, PERMISSION_DENIED, STORAGE_ERROR, DATABASE_CORRUPT, MIGRATION_FAILED,
CONFIG_INVALID, LIFECYCLE_ERROR, INTERNAL_ERROR. Validation errors report locations and messages, never the
offending input values. Unexpected exceptions become `INTERNAL_ERROR` with a generic message (details only in
the log, correlated by `request_id`).

**Concurrency, timeouts, cancellation.** Each request runs as its own asyncio task under `asyncio.timeout`;
per-connection in-flight cap 32 (`RESOURCE_EXHAUSTED`), connection cap 8. `request.cancel` and client
disconnects cancel the task. On SIGTERM/SIGINT the server stops accepting, answers new requests with
`SHUTTING_DOWN`, drains in-flight work for up to `drain_timeout_ms` (5 s), then cancels the rest.

**Machine-readable schema.** `schemas/ipc/v1/client_message.schema.json`, `server_message.schema.json`,
`error_codes.schema.json` and one example per message type, generated from the Pydantic models
(`scripts/export_schemas.sh`). A Python test fails if the committed files drift from the models; Swift tests
decode and re-encode every example and check the Swift `ErrorCode` list equals the exported enum.

## 4. Database schema (SQLite, `<base>/data/lai.sqlite3`)

Connection policy, verified after opening (startup fails if any pragma did not take): `foreign_keys=ON`,
`journal_mode=WAL`, `synchronous=FULL` (this file is the single source of truth and write volume is low, so
durability of every commit is worth the fsync), `busy_timeout=5000`; explicit
`BEGIN IMMEDIATE` transactions (Python `autocommit=True` mode, no implicit transactions). All tables are
`STRICT`. Every startup runs `PRAGMA quick_check` (configurable `full`/`off`) plus `foreign_key_check`.

**Migrations.** `schema_migrations(version INTEGER PK, name, checksum sha256, applied_at)`. Each migration
runs in its own `BEGIN IMMEDIATE` transaction with `foreign_key_check` before `COMMIT`; failure rolls back
completely (`MIGRATION_FAILED`). Re-running is a no-op. The runner refuses a database whose schema is newer
than the code, or whose applied migration's checksum no longer matches the file. An existing database is
backed up before pending migrations are applied.

```sql
-- 0001_foundation
CREATE TABLE settings (key TEXT PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 128),
                       value_json TEXT NOT NULL CHECK (json_valid(value_json)),
                       updated_at TEXT NOT NULL, updated_by TEXT NOT NULL) STRICT;
CREATE TABLE audit_log (id INTEGER PRIMARY KEY AUTOINCREMENT, occurred_at TEXT NOT NULL,
                        event_type TEXT NOT NULL, actor TEXT NOT NULL,
                        outcome TEXT NOT NULL CHECK (outcome IN ('success','failure','denied')),
                        request_id TEXT, session_id TEXT,
                        details_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(details_json))) STRICT;
-- indexes on occurred_at, (event_type, occurred_at), request_id (partial)
-- triggers audit_log_no_update / audit_log_no_delete → RAISE(ABORT): append-only

-- 0002_memory_fts
CREATE TABLE memory_sessions (id TEXT PRIMARY KEY CHECK (length(id) = 36), title TEXT,
                              created_at TEXT NOT NULL, updated_at TEXT NOT NULL) STRICT;
CREATE TABLE memory_items (id INTEGER PRIMARY KEY,
                           session_id TEXT NOT NULL REFERENCES memory_sessions(id) ON DELETE CASCADE,
                           role TEXT NOT NULL CHECK (role IN ('system','user','assistant','tool','summary')),
                           content TEXT NOT NULL, token_count INTEGER NOT NULL CHECK (token_count >= 0),
                           created_at TEXT NOT NULL,
                           rolled_over INTEGER NOT NULL DEFAULT 0 CHECK (rolled_over IN (0,1))) STRICT;
-- indexes (session_id, id) and partial (session_id, id) WHERE rolled_over = 0
CREATE VIRTUAL TABLE memory_items_fts USING fts5(content, content='memory_items', content_rowid='id',
                                                 tokenize='unicode61 remove_diacritics 2');
-- triggers memory_items_ai / _ad / _au keep the external-content index in sync
```

**Secrets policy.** No secret is stored in SQLite. `SettingsStore` rejects keys that look like secrets
(`*token`, `*password*`, `*api_key*`, `*cookie*`, `*oauth*`, …) with `PERMISSION_DENIED`, and only accepts keys
in a typed registry (`ui.launch_at_login`, `ui.show_notifications`, `memory.context_token_budget`,
`scheduler.enabled`). Audit details are passed through the same redaction as logs. Account credentials are
modelled as Keychain references only.

**Backup and recovery.** Backups use the SQLite online backup API into `*.partial` (0600), are
integrity-checked, fsynced and atomically renamed; the newest 5 are kept. Taken on demand
(`storage.backup`), before migrations, and on shutdown. If opening or the startup check finds corruption
(SQLITE_CORRUPT / SQLITE_NOTADB or failed `quick_check`), the database and its `-wal/-shm/-journal` are moved
to `quarantine/<timestamp>/`, the newest backup that passes `integrity_check` is restored, otherwise a fresh
database is initialised; the outcome (`restored_from_backup` / `reinitialized`) is logged and audited.

## 5. Lifecycle, configuration, logging

* Components start in order `instance_lock → database → audit_marker → ipc_server`; a failure stops the
  already-started ones in reverse and exits with code 3 (`LIFECYCLE_ERROR` with the component name).
  SIGTERM/SIGINT → graceful drain → reverse stop → shutdown backup, `PRAGMA optimize`, WAL checkpoint, socket
  and token removed, exit 0.
* Settings (`pydantic-settings`, frozen, `extra=forbid`): defaults < TOML file (`--config`, `$LAI_CONFIG_FILE`
  or `<base>/config.toml`) < environment (`LAI_SECTION__FIELD`) < CLI flags. Invalid config → exit 2 with
  `CONFIG_INVALID` and per-field errors.
* Logs: one JSON object per line (`ts`, `level`, `logger`, `event`, `pid`, `request_id`, `connection_id`,
  `fields`, `exception`) to stderr and a rotating 0600 file; secret-looking fields are redacted.
* CLI exit codes: 0 ok, 1 runtime error, 2 config error, 3 startup failure.

## 6. Actual test results (2026-12-18)

`cd core && ../.venv/bin/pytest -q`
```
........................................................................ [ 49%]
........................................................................ [ 99%]
.                                                                        [100%]
145 passed in 3.79s
```

Per file (collected):
```
  30 tests/integration/test_ipc_server.py
   7 tests/integration/test_process_lifecycle.py
   6 tests/unit/test_auth_token.py
  15 tests/unit/test_config.py
  13 tests/unit/test_database.py
   7 tests/unit/test_framing.py
   6 tests/unit/test_import_layers.py
  32 tests/unit/test_ipc_codec.py
   6 tests/unit/test_lifecycle.py
   4 tests/unit/test_logging.py
  12 tests/unit/test_migrations.py
   3 tests/unit/test_peercred.py
   4 tests/unit/test_schema_export.py
```

`cd core && ../.venv/bin/mypy` (strict, `src` + `tests`)
```
Success: no issues found in 72 source files
```

`cd apps/macos && swift build`
```
Building for debugging...
Build complete! (0.14초)
```
(A clean `rm -rf .build && swift build` also completes with no warnings.)

`cd apps/macos && swift test` (swift-testing; the XCTest line is SwiftPM's empty XCTest pass)
```
✔ Suite "Framing, socket transport and token file" passed after 0.007 seconds.
✔ Suite "Wire protocol Codable models" passed after 0.008 seconds.
✔ Suite "End-to-end against the Python core" passed after 0.956 seconds.
✔ Test run with 29 tests in 3 suites passed after 0.956 seconds.
	 Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.001) seconds
```

Swift tests:
```
✔ Test "client examples decode and round-trip" with 5 test cases
✔ Test "every committed example has a Swift model" with 1 test case
✔ Test "server examples decode and round-trip" with 6 test cases
✔ Test connectRejectsOverlongPath()
✔ Test corePathsResolveFromEnvironment()
✔ Test datesParseWithOffsetsAndFractions()
✔ Test decodedFieldsMatchExample()
✔ Test encodesSnakeCaseLowercaseUUIDAndMicroseconds()
✔ Test errorCodesMatchExportedSchema()
✔ Test formatDateCarriesRoundedMicroseconds()
✔ Test framingEncodesBigEndianLength()
✔ Test framingRejectsOversizeAndEmpty()
✔ Test handshakePingHealthBackupCancel()
✔ Test launcherLocatesRepositoryVenv()
✔ Test readFrameRejectsOversizeHeader()
✔ Test readOnClosedPeerReportsConnectionClosed()
✔ Test rejectsEmptyPayloadWithContent()
✔ Test rejectsMissingRequiredField()
✔ Test rejectsUnknownComponentKey()
✔ Test rejectsUnknownEnvelopeKey()
✔ Test rejectsUnknownMessageType()
✔ Test rejectsUnknownPayloadKey()
✔ Test rejectsUnsupportedProtocolVersion()
✔ Test run with 29 tests in 3 suites
✔ Test sigtermShutsDownGracefullyAndClientSeesDisconnect()
✔ Test socketPairFramesRoundTripAndPeerIsCurrentUser()
✔ Test timeoutAboveServerMaximumIsAStructuredError()
✔ Test tokenFileChecks()
✔ Test unknownErrorCodeIsPreserved()
✔ Test wrongTokenIsRejected()
```

The four end-to-end Swift tests start the real Python core from `.venv` in a private `/tmp` directory and
cover: handshake, ping, health (all four components running), backup, cancel of an unknown id, 20 concurrent
multiplexed pings, a server-side `VALIDATION_FAILED` that leaves the connection usable, wrong token →
`AUTH_FAILED`, and SIGTERM → client sees the disconnect, socket and token removed.

**Manual check of the app.** `LAI_BASE_DIR=<tmp> .build/debug/LocalAIAssistant`: the app found
`.venv/bin/python`, launched the core, and authenticated (audit row `ipc.client_authenticated`,
`client_name=LocalAIAssistant`, `peer_uid=501`); `lai_core health` reported `ok`; sending SIGTERM to the app
stopped the core gracefully (`core.stopping` audited, socket and token removed). The menu bar UI itself was
not visually inspected in this run.

## 7. Known limitations / decisions for later phases

* FTS5 uses `unicode61`, which splits on whitespace/punctuation; Korean search will match whole eojeol only.
  A trigram or morphological tokenizer should be chosen when Memory Manager is implemented (new migration).
* `audit_log` is append-only by trigger; a future retention policy needs a migration that replaces the
  delete trigger with an explicit, audited purge path.
* The app is a SwiftPM executable, not a signed `.app` bundle; bundling, code signing, launch-at-login and
  packaging the Python runtime are later-phase work. Core discovery currently relies on the repository `.venv`
  (or `LAI_CORE_PYTHON` / `LAI_REPO_ROOT`).
* The ten component boundaries are interfaces only (by design for Phase 1); no model, browser, screen or
  account functionality is implemented yet.
