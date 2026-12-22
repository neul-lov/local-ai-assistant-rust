-- 0010: website sign-ins (Settings › Accounts).
--
-- One row per saved sign-in. The password and the session cookies are NEVER stored here: both live
-- in the macOS Keychain (services com.localaiassistant.accounts.login.<id> and .session.<id>).

CREATE TABLE site_logins (
    id            TEXT    PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    name          TEXT    NOT NULL UNIQUE COLLATE NOCASE CHECK (length(name) BETWEEN 1 AND 80),
    login_url     TEXT    NOT NULL CHECK (length(login_url) BETWEEN 1 AND 2048),
    origin        TEXT    NOT NULL CHECK (length(origin) BETWEEN 1 AND 300),
    username      TEXT    NOT NULL CHECK (length(username) <= 320),
    has_password  INTEGER NOT NULL CHECK (has_password IN (0, 1)),
    agent_access  INTEGER NOT NULL CHECK (agent_access IN (0, 1)),
    signed_in_at  TEXT,
    last_used_at  TEXT,
    created_at    TEXT    NOT NULL
) STRICT;
