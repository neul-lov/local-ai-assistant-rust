-- 0004: Phase 3 — immutable raw archive, structured long-term memory, context lifecycle, agent tasks.
--
-- SQLite is the single source of truth. Raw events (messages, tool calls, task events, snapshots)
-- are immutable: no UPDATE ever, DELETE only while an erasure request is executing (user-requested
-- deletion propagates through ON DELETE CASCADE and the erasure procedure in the memory store).
-- Search tables (*_fts) are contentless FTS5 indexes whose text is produced by the core's Korean-aware
-- indexer (syllable bigrams + words), so they are rebuilt from the base tables if ever lost.

-- --------------------------------------------------------------------------- erasure

CREATE TABLE erasure_requests (
    id            TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    target_kind   TEXT NOT NULL CHECK (target_kind IN ('memory', 'session', 'event', 'task', 'all', 'retention')),
    target_id     TEXT,
    requested_by  TEXT NOT NULL,
    reason        TEXT,
    state         TEXT NOT NULL CHECK (state IN ('executing', 'done')),
    removed       TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(removed)),
    created_at    TEXT NOT NULL,
    finished_at   TEXT
) STRICT;

CREATE INDEX idx_erasure_executing ON erasure_requests (state) WHERE state = 'executing';

-- --------------------------------------------------------------------------- raw archive

CREATE TABLE archive_events (
    id              INTEGER PRIMARY KEY,
    -- Idempotency key: the same logical event is archived once (e.g. "item:42", "step:<task>:3").
    event_uid       TEXT NOT NULL UNIQUE,
    session_id      TEXT,
    task_id         TEXT,
    kind            TEXT NOT NULL CHECK (kind IN (
                        'message', 'tool_call', 'tool_result', 'task_event', 'task_snapshot',
                        'consolidation', 'document')),
    role            TEXT CHECK (role IS NULL OR role IN ('system', 'user', 'assistant', 'tool', 'summary')),
    -- Who produced the content: only 'user' and 'system' content can ground verified facts.
    trust           TEXT NOT NULL CHECK (trust IN ('user', 'system', 'model', 'tool', 'untrusted')),
    content         TEXT NOT NULL,
    metadata        TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(metadata)),
    token_count     INTEGER CHECK (token_count IS NULL OR token_count >= 0),
    content_sha256  TEXT NOT NULL CHECK (length(content_sha256) = 64),
    created_at      TEXT NOT NULL
) STRICT;

CREATE INDEX idx_archive_session ON archive_events (session_id, id);
CREATE INDEX idx_archive_task ON archive_events (task_id, id) WHERE task_id IS NOT NULL;

CREATE TRIGGER archive_events_immutable BEFORE UPDATE ON archive_events
BEGIN
    SELECT RAISE(ABORT, 'archive_events is immutable');
END;

CREATE TRIGGER archive_events_guarded_delete BEFORE DELETE ON archive_events
WHEN NOT EXISTS (SELECT 1 FROM erasure_requests WHERE state = 'executing')
BEGIN
    SELECT RAISE(ABORT, 'archive_events rows are removed only by an erasure request');
END;

CREATE VIRTUAL TABLE archive_events_fts USING fts5 (
    search_text,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER archive_events_fts_ad AFTER DELETE ON archive_events
BEGIN
    DELETE FROM archive_events_fts WHERE rowid = old.id;
END;

-- --------------------------------------------------------------------------- long-term memory

CREATE TABLE memories (
    id                INTEGER PRIMARY KEY,
    uid               TEXT NOT NULL UNIQUE CHECK (length(uid) = 36),
    kind              TEXT NOT NULL CHECK (kind IN ('semantic', 'episodic', 'procedural', 'relational', 'working')),
    subject           TEXT NOT NULL CHECK (length(subject) BETWEEN 1 AND 200),
    predicate         TEXT CHECK (predicate IS NULL OR length(predicate) BETWEEN 1 AND 200),
    object            TEXT CHECK (object IS NULL OR length(object) <= 2000),
    content           TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 4000),
    content_norm      TEXT NOT NULL,
    status            TEXT NOT NULL CHECK (status IN ('candidate', 'active', 'disputed', 'superseded', 'retracted')),
    verification      TEXT NOT NULL CHECK (verification IN (
                          'user_stated', 'user_confirmed', 'tool_observed', 'model_inferred', 'untrusted_source')),
    sensitivity       TEXT NOT NULL CHECK (sensitivity IN ('normal', 'personal', 'sensitive')),
    confidence        REAL NOT NULL CHECK (confidence BETWEEN 0.0 AND 1.0),
    importance        REAL NOT NULL CHECK (importance BETWEEN 0.0 AND 1.0),
    version           INTEGER NOT NULL CHECK (version >= 1),
    session_id        TEXT,
    task_id           TEXT,
    superseded_by     INTEGER REFERENCES memories (id) ON DELETE SET NULL,
    created_by        TEXT NOT NULL,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    valid_until       TEXT,
    last_accessed_at  TEXT,
    access_count      INTEGER NOT NULL DEFAULT 0 CHECK (access_count >= 0),
    -- Working memory always belongs to a session or a task.
    CHECK (kind <> 'working' OR session_id IS NOT NULL OR task_id IS NOT NULL),
    -- Verified statuses need a verified origin: model guesses and untrusted documents stay candidates
    -- (or disputed) until the user confirms them.
    CHECK (status NOT IN ('active') OR verification IN ('user_stated', 'user_confirmed', 'tool_observed'))
) STRICT;

CREATE INDEX idx_memories_slot ON memories (subject, predicate) WHERE status IN ('candidate', 'active', 'disputed');
CREATE INDEX idx_memories_norm ON memories (content_norm);
CREATE INDEX idx_memories_status ON memories (status, kind);
CREATE INDEX idx_memories_scope ON memories (session_id, task_id) WHERE kind = 'working';

CREATE TRIGGER memories_guarded_delete BEFORE DELETE ON memories
WHEN NOT EXISTS (SELECT 1 FROM erasure_requests WHERE state = 'executing')
BEGIN
    SELECT RAISE(ABORT, 'memories are removed only by an erasure request');
END;

-- Version history: one row per version, append-only.
CREATE TABLE memory_versions (
    memory_id      INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    version        INTEGER NOT NULL CHECK (version >= 1),
    content        TEXT NOT NULL,
    object         TEXT,
    status         TEXT NOT NULL,
    verification   TEXT NOT NULL,
    confidence     REAL NOT NULL,
    importance     REAL NOT NULL,
    changed_by     TEXT NOT NULL,
    change_reason  TEXT NOT NULL,
    changed_at     TEXT NOT NULL,
    PRIMARY KEY (memory_id, version)
) STRICT;

CREATE TRIGGER memory_versions_immutable BEFORE UPDATE ON memory_versions
BEGIN
    SELECT RAISE(ABORT, 'memory_versions is append-only');
END;

CREATE TRIGGER memory_versions_guarded_delete BEFORE DELETE ON memory_versions
WHEN NOT EXISTS (SELECT 1 FROM erasure_requests WHERE state = 'executing')
BEGIN
    SELECT RAISE(ABORT, 'memory_versions rows are removed only by an erasure request');
END;

-- Provenance: where each memory came from. Deleting the source event deletes the link (and the
-- erasure procedure then removes memories left without any source).
CREATE TABLE memory_sources (
    id                 INTEGER PRIMARY KEY,
    memory_id          INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    source_kind        TEXT NOT NULL CHECK (source_kind IN ('archive_event', 'memory', 'user_input')),
    archive_event_id   INTEGER REFERENCES archive_events (id) ON DELETE CASCADE,
    source_memory_id   INTEGER REFERENCES memories (id) ON DELETE CASCADE,
    excerpt            TEXT NOT NULL DEFAULT '',
    trust              TEXT NOT NULL CHECK (trust IN ('user', 'system', 'model', 'tool', 'untrusted')),
    added_by           TEXT NOT NULL,
    added_at           TEXT NOT NULL,
    CHECK ((source_kind = 'archive_event') = (archive_event_id IS NOT NULL)),
    CHECK ((source_kind = 'memory') = (source_memory_id IS NOT NULL))
) STRICT;

CREATE INDEX idx_memory_sources_memory ON memory_sources (memory_id);
CREATE INDEX idx_memory_sources_event ON memory_sources (archive_event_id) WHERE archive_event_id IS NOT NULL;
CREATE UNIQUE INDEX idx_memory_sources_unique ON memory_sources (
    memory_id, source_kind, coalesce(archive_event_id, 0), coalesce(source_memory_id, 0), excerpt);

CREATE TABLE memory_links (
    from_id     INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    to_id       INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    relation    TEXT NOT NULL CHECK (relation IN (
                    'related_to', 'supports', 'contradicts', 'derived_from', 'about', 'part_of', 'supersedes')),
    confidence  REAL NOT NULL CHECK (confidence BETWEEN 0.0 AND 1.0),
    created_by  TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (from_id, to_id, relation),
    CHECK (from_id <> to_id)
) STRICT;

CREATE INDEX idx_memory_links_to ON memory_links (to_id);

CREATE TABLE memory_tags (
    memory_id  INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    tag        TEXT NOT NULL CHECK (length(tag) BETWEEN 1 AND 64),
    PRIMARY KEY (memory_id, tag)
) STRICT;

CREATE INDEX idx_memory_tags_tag ON memory_tags (tag);

-- Extension point for Korean embedding models (vector / hybrid retrieval); one row per model.
CREATE TABLE memory_embeddings (
    memory_id       INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
    model           TEXT NOT NULL,
    dim             INTEGER NOT NULL CHECK (dim > 0),
    vector          BLOB NOT NULL CHECK (length(vector) = dim * 4),
    content_sha256  TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    PRIMARY KEY (memory_id, model)
) STRICT;

CREATE VIRTUAL TABLE memories_fts USING fts5 (
    search_text,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER memories_fts_ad AFTER DELETE ON memories
BEGIN
    DELETE FROM memories_fts WHERE rowid = old.id;
END;

-- --------------------------------------------------------------------------- context lifecycle

-- Compact context summaries: the running summary that replaces retired messages in the live context.
CREATE TABLE context_summaries (
    id               INTEGER PRIMARY KEY,
    session_id       TEXT NOT NULL REFERENCES memory_sessions (id) ON DELETE CASCADE,
    generation       INTEGER NOT NULL CHECK (generation >= 1),
    content          TEXT NOT NULL,
    token_count      INTEGER NOT NULL CHECK (token_count >= 0),
    covers_to_item   INTEGER NOT NULL,
    run_id           TEXT NOT NULL UNIQUE,
    model_id         TEXT,
    created_at       TEXT NOT NULL,
    UNIQUE (session_id, generation)
) STRICT;

-- Handoff summaries: what was going on (open tasks, decisions, next steps) when a context closed.
CREATE TABLE handoff_summaries (
    id               INTEGER PRIMARY KEY,
    session_id       TEXT NOT NULL REFERENCES memory_sessions (id) ON DELETE CASCADE,
    generation       INTEGER NOT NULL CHECK (generation >= 1),
    content          TEXT NOT NULL,
    open_tasks       TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(open_tasks)),
    run_id           TEXT NOT NULL UNIQUE,
    model_id         TEXT,
    created_at       TEXT NOT NULL,
    UNIQUE (session_id, generation)
) STRICT;

-- One generation per live context of a session; generation N+1 opens only after it was verified.
CREATE TABLE context_generations (
    session_id    TEXT NOT NULL REFERENCES memory_sessions (id) ON DELETE CASCADE,
    generation    INTEGER NOT NULL CHECK (generation >= 1),
    state         TEXT NOT NULL CHECK (state IN ('active', 'closed')),
    opened_at     TEXT NOT NULL,
    closed_at     TEXT,
    closed_by_run TEXT,
    PRIMARY KEY (session_id, generation)
) STRICT;

CREATE UNIQUE INDEX idx_context_one_active ON context_generations (session_id) WHERE state = 'active';

-- Consolidation runs are resumable state machines; every stage is idempotent.
CREATE TABLE consolidation_runs (
    id             TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    session_id     TEXT NOT NULL REFERENCES memory_sessions (id) ON DELETE CASCADE,
    generation     INTEGER NOT NULL,
    trigger        TEXT NOT NULL CHECK (trigger IN ('prepare', 'urgent', 'manual')),
    stage          TEXT NOT NULL CHECK (stage IN (
                       'started', 'raw_preserved', 'task_snapshotted', 'extracted', 'validated',
                       'committed', 'context_verified', 'completed', 'failed')),
    retire_to_item INTEGER NOT NULL,
    tokens_before  INTEGER NOT NULL,
    tokens_after   INTEGER,
    state          TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(state)),
    attempts       INTEGER NOT NULL DEFAULT 0,
    error          TEXT,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL
) STRICT;

CREATE UNIQUE INDEX idx_consolidation_one_open ON consolidation_runs (session_id)
    WHERE stage NOT IN ('completed', 'failed');

-- --------------------------------------------------------------------------- agent

CREATE TABLE agent_tasks (
    id             TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    session_id     TEXT REFERENCES memory_sessions (id) ON DELETE SET NULL,
    goal           TEXT NOT NULL CHECK (length(goal) BETWEEN 1 AND 100000),
    status         TEXT NOT NULL CHECK (status IN (
                       'queued', 'running', 'waiting_approval', 'interrupted', 'cancelled', 'succeeded', 'failed')),
    allowed_tools  TEXT NOT NULL CHECK (json_valid(allowed_tools)),
    max_steps      INTEGER NOT NULL CHECK (max_steps BETWEEN 1 AND 100),
    step_count     INTEGER NOT NULL DEFAULT 0,
    tool_calls     INTEGER NOT NULL DEFAULT 0,
    -- Set once untrusted content (documents, tool output from outside) entered the task.
    tainted        INTEGER NOT NULL DEFAULT 0 CHECK (tainted IN (0, 1)),
    answer         TEXT,
    error_code     TEXT,
    error          TEXT,
    requested_by   TEXT NOT NULL,
    resume_count   INTEGER NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    finished_at    TEXT
) STRICT;

CREATE INDEX idx_agent_tasks_status ON agent_tasks (status, updated_at);

CREATE TABLE agent_steps (
    task_id      TEXT NOT NULL REFERENCES agent_tasks (id) ON DELETE CASCADE,
    seq          INTEGER NOT NULL CHECK (seq >= 1),
    phase        TEXT NOT NULL CHECK (phase IN ('plan', 'execute', 'observe', 'evaluate')),
    status       TEXT NOT NULL CHECK (status IN ('started', 'completed', 'failed', 'unknown_outcome')),
    tool         TEXT,
    arguments    TEXT CHECK (arguments IS NULL OR json_valid(arguments)),
    output       TEXT CHECK (output IS NULL OR json_valid(output)),
    error_code   TEXT,
    started_at   TEXT NOT NULL,
    finished_at  TEXT,
    PRIMARY KEY (task_id, seq)
) STRICT;

-- A step is written before it runs ('started') and finished exactly once.
CREATE TRIGGER agent_steps_finish_once BEFORE UPDATE ON agent_steps
WHEN old.status <> 'started'
    OR new.task_id <> old.task_id OR new.seq <> old.seq OR new.phase <> old.phase
    OR new.started_at <> old.started_at
BEGIN
    SELECT RAISE(ABORT, 'agent_steps rows are finished exactly once');
END;
