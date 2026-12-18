-- 0001: settings + append-only audit log.
-- Auth secrets (IPC token, OAuth tokens, passwords) are NEVER stored in this database.

CREATE TABLE settings (
    key         TEXT PRIMARY KEY NOT NULL CHECK (length(key) BETWEEN 1 AND 128),
    value_json  TEXT NOT NULL CHECK (json_valid(value_json)),
    updated_at  TEXT NOT NULL,
    updated_by  TEXT NOT NULL CHECK (length(updated_by) BETWEEN 1 AND 128)
) STRICT;

CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at  TEXT NOT NULL,
    event_type   TEXT NOT NULL CHECK (length(event_type) BETWEEN 1 AND 128),
    actor        TEXT NOT NULL CHECK (length(actor) BETWEEN 1 AND 128),
    outcome      TEXT NOT NULL CHECK (outcome IN ('success', 'failure', 'denied')),
    request_id   TEXT,
    session_id   TEXT,
    details_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(details_json))
) STRICT;

CREATE INDEX idx_audit_log_occurred_at ON audit_log (occurred_at);
CREATE INDEX idx_audit_log_event_type ON audit_log (event_type, occurred_at);
CREATE INDEX idx_audit_log_request_id ON audit_log (request_id) WHERE request_id IS NOT NULL;

CREATE TRIGGER audit_log_no_update BEFORE UPDATE ON audit_log
BEGIN
    SELECT RAISE(ABORT, 'audit_log is append-only');
END;

CREATE TRIGGER audit_log_no_delete BEFORE DELETE ON audit_log
BEGIN
    SELECT RAISE(ABORT, 'audit_log is append-only');
END;
