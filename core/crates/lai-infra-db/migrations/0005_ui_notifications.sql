-- 0005: Phase 4 — outbox of notifications the core pushes to the native app (ui.subscribe / ui.ack).
--
-- A notification stays deliverable until the app acknowledges it or it expires (600 s by default),
-- so an app that reconnects within that window receives what it missed. Bodies are display text
-- only: never secrets, never raw page content (previews are neutralized and shortened).

CREATE TABLE ui_notifications (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    uid           TEXT NOT NULL UNIQUE CHECK (length(uid) = 36),
    kind          TEXT NOT NULL CHECK (kind IN (
                      'approval_required', 'approval_resolved', 'task_update', 'browser', 'system')),
    level         TEXT NOT NULL CHECK (level IN ('info', 'warning', 'error')),
    title         TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 256),
    body          TEXT NOT NULL CHECK (length(body) <= 4096),
    approval_id   TEXT CHECK (approval_id IS NULL OR length(approval_id) = 36),
    task_id       TEXT CHECK (task_id IS NULL OR length(task_id) = 36),
    confirm       INTEGER NOT NULL DEFAULT 0 CHECK (confirm IN (0, 1)),
    created_at    TEXT NOT NULL,
    expires_at    TEXT NOT NULL,
    delivered_at  TEXT,
    acked_at      TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0)
) STRICT;

CREATE INDEX idx_ui_notifications_open ON ui_notifications (seq) WHERE acked_at IS NULL;
CREATE INDEX idx_ui_notifications_approval ON ui_notifications (approval_id) WHERE approval_id IS NOT NULL;

-- Only delivery bookkeeping may change; the message itself is immutable.
CREATE TRIGGER ui_notifications_immutable
BEFORE UPDATE OF uid, kind, level, title, body, approval_id, task_id, confirm, created_at, expires_at
ON ui_notifications
BEGIN
    SELECT RAISE(ABORT, 'ui_notifications content is immutable');
END;
