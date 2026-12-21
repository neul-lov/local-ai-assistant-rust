-- 0009: Phase 8.5 — persisted progress of the batch (re)embedding of long-term memories.
--
-- One row per job. `cursor` is the last memories.id the job has processed (memories are visited in
-- id order), so a job interrupted by a core restart resumes after it; re-running a batch is
-- harmless because embeddings are upserted per (memory_id, model) and skipped when up to date.

CREATE TABLE embedding_reindex_jobs (
    id           TEXT    PRIMARY KEY CHECK (length(id) = 36),
    model_id     TEXT    NOT NULL,
    status       TEXT    NOT NULL CHECK (status IN ('running', 'paused', 'completed', 'cancelled', 'failed')),
    total        INTEGER NOT NULL DEFAULT 0 CHECK (total >= 0),
    done         INTEGER NOT NULL DEFAULT 0 CHECK (done >= 0),
    failed       INTEGER NOT NULL DEFAULT 0 CHECK (failed >= 0),
    force        INTEGER NOT NULL DEFAULT 0 CHECK (force IN (0, 1)),
    cursor       INTEGER NOT NULL DEFAULT 0,
    pause_reason TEXT,
    error        TEXT,
    started_at   TEXT    NOT NULL,
    updated_at   TEXT    NOT NULL,
    finished_at  TEXT
) STRICT;

CREATE INDEX idx_embedding_reindex_jobs_started ON embedding_reindex_jobs (started_at);
