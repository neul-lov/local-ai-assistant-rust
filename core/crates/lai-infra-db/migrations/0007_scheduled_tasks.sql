-- 0007: Phase 7 (Rust core only) — task scheduler.
--
-- `scheduled_tasks`: one row per task. The kind is constrained to the fixed allowlist; trigger,
-- arguments and retry policy are validated JSON.
--
-- `scheduled_task_runs`: one row per execution slot. `UNIQUE (task_id, scheduled_for)` is the
-- slot claim: a run row is inserted (or an interrupted/failed one retried, raising `attempt`)
-- inside a BEGIN IMMEDIATE transaction before anything runs, so a restart, a sleep/wake cycle
-- or two racing callers can never execute the same slot twice.

CREATE TABLE scheduled_tasks (
    id                  TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    name                TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    kind                TEXT NOT NULL CHECK (kind IN ('agent_goal', 'backup', 'reminder')),
    trigger_json        TEXT NOT NULL CHECK (json_valid(trigger_json)),
    arguments_json      TEXT NOT NULL CHECK (json_valid(arguments_json)),
    retry_json          TEXT NOT NULL CHECK (json_valid(retry_json)),
    max_runtime_seconds INTEGER NOT NULL DEFAULT 600 CHECK (max_runtime_seconds > 0),
    priority            INTEGER NOT NULL DEFAULT 3 CHECK (priority BETWEEN 1 AND 5),
    enabled             INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    paused              INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    expires_at          TEXT,
    next_run_at         TEXT,
    last_run_at         TEXT,
    status              TEXT NOT NULL CHECK (status IN (
                            'scheduled', 'running', 'succeeded', 'failed', 'cancelled',
                            'paused', 'interrupted', 'skipped')),
    attempts            INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    last_error          TEXT CHECK (last_error IS NULL OR length(last_error) <= 2000),
    run_count           INTEGER NOT NULL DEFAULT 0 CHECK (run_count >= 0),
    idempotency_key     TEXT CHECK (idempotency_key IS NULL OR length(idempotency_key) BETWEEN 1 AND 128),
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE (idempotency_key)
) STRICT;

CREATE TABLE scheduled_task_runs (
    id            TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    task_id       TEXT NOT NULL REFERENCES scheduled_tasks (id) ON DELETE CASCADE,
    scheduled_for TEXT NOT NULL,
    attempt       INTEGER NOT NULL DEFAULT 1 CHECK (attempt >= 1 AND attempt <= 5),
    status        TEXT NOT NULL CHECK (status IN (
                      'running', 'succeeded', 'failed', 'skipped', 'interrupted', 'cancelled')),
    started_at    TEXT NOT NULL,
    finished_at   TEXT,
    error         TEXT CHECK (error IS NULL OR length(error) <= 2000),
    result_json   TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(result_json)),
    agent_task_id TEXT CHECK (agent_task_id IS NULL OR length(agent_task_id) = 36),
    UNIQUE (task_id, scheduled_for)
) STRICT;

CREATE INDEX idx_scheduled_tasks_due ON scheduled_tasks (status, next_run_at);
CREATE INDEX idx_scheduled_task_runs_task ON scheduled_task_runs (task_id, scheduled_for);
CREATE INDEX idx_scheduled_task_runs_started ON scheduled_task_runs (started_at);
