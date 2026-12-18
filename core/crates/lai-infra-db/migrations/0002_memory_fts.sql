-- 0002: persistent memory foundation (sessions, items) + FTS5 full-text index.
-- memory_items_fts is an external-content FTS5 table kept in sync by triggers.

CREATE TABLE memory_sessions (
    id          TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 36),
    title       TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
) STRICT;

CREATE TABLE memory_items (
    id           INTEGER PRIMARY KEY,
    session_id   TEXT NOT NULL REFERENCES memory_sessions (id) ON DELETE CASCADE,
    role         TEXT NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool', 'summary')),
    content      TEXT NOT NULL,
    token_count  INTEGER NOT NULL CHECK (token_count >= 0),
    created_at   TEXT NOT NULL,
    rolled_over  INTEGER NOT NULL DEFAULT 0 CHECK (rolled_over IN (0, 1))
) STRICT;

CREATE INDEX idx_memory_items_session ON memory_items (session_id, id);
CREATE INDEX idx_memory_items_live ON memory_items (session_id, id) WHERE rolled_over = 0;

CREATE VIRTUAL TABLE memory_items_fts USING fts5 (
    content,
    content = 'memory_items',
    content_rowid = 'id',
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER memory_items_ai AFTER INSERT ON memory_items
BEGIN
    INSERT INTO memory_items_fts (rowid, content) VALUES (new.id, new.content);
END;

CREATE TRIGGER memory_items_ad AFTER DELETE ON memory_items
BEGIN
    INSERT INTO memory_items_fts (memory_items_fts, rowid, content) VALUES ('delete', old.id, old.content);
END;

CREATE TRIGGER memory_items_au AFTER UPDATE OF content ON memory_items
BEGIN
    INSERT INTO memory_items_fts (memory_items_fts, rowid, content) VALUES ('delete', old.id, old.content);
    INSERT INTO memory_items_fts (rowid, content) VALUES (new.id, new.content);
END;
