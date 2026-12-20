-- 0006: Phase 6 (Rust core only) — linked accounts of the Account Hub.
--
-- One row per linked account. Tokens are NEVER stored here: the refresh token lives in the macOS
-- Keychain under `keychain_service` (written by the native helper), the access token only in the
-- core's memory. A CHECK keeps anything that looks like a Google token out of the text columns.

CREATE TABLE accounts (
    id                 TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    provider           TEXT NOT NULL CHECK (provider IN ('google')),
    email              TEXT NOT NULL CHECK (length(email) BETWEEN 3 AND 320),
    display_name       TEXT CHECK (display_name IS NULL OR length(display_name) <= 200),
    scopes_json        TEXT NOT NULL CHECK (json_valid(scopes_json)),
    keychain_service   TEXT NOT NULL UNIQUE
                       CHECK (keychain_service LIKE 'com.localaiassistant.accounts.%'),
    status             TEXT NOT NULL CHECK (status IN ('linked', 'needs_relink')),
    linked_at          TEXT NOT NULL,
    last_refreshed_at  TEXT,
    last_error         TEXT CHECK (last_error IS NULL OR length(last_error) <= 2000),
    UNIQUE (provider, email),
    CHECK (instr(coalesce(last_error, '') || coalesce(display_name, ''), 'ya29.') = 0),
    CHECK (instr(coalesce(last_error, '') || coalesce(display_name, ''), '1//') = 0)
) STRICT;
