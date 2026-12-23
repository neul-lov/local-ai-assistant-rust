-- 0011: what must stay on this Mac (hybrid model routing).
--
-- `local_only` marks conversations, agent tasks and memories whose content is never sent to a cloud
-- model. It is set once and never taken back. Triggers carry it along, so it does not depend on
-- which code path writes: a task's mark reaches its conversation, and both reach the memories that
-- were taken from them.

ALTER TABLE memory_sessions ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0 CHECK (local_only IN (0, 1));
ALTER TABLE agent_tasks     ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0 CHECK (local_only IN (0, 1));
ALTER TABLE memories        ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0 CHECK (local_only IN (0, 1));

-- Everything from before there was a cloud model was said to an assistant that ran entirely on this
-- Mac, screen and account content included, so it stays here. (A blank conversation holds nothing.)
UPDATE agent_tasks SET local_only = 1;
UPDATE memories SET local_only = 1;
UPDATE memory_sessions SET local_only = 1
WHERE EXISTS (SELECT 1 FROM memory_items i WHERE i.session_id = memory_sessions.id)
   OR EXISTS (SELECT 1 FROM archive_events e WHERE e.session_id = memory_sessions.id)
   OR EXISTS (SELECT 1 FROM agent_tasks t WHERE t.session_id = memory_sessions.id);

CREATE TRIGGER memory_sessions_local_only_final BEFORE UPDATE OF local_only ON memory_sessions
WHEN old.local_only = 1 AND new.local_only = 0
BEGIN
    SELECT RAISE(ABORT, 'a local-only conversation stays local-only');
END;

CREATE TRIGGER agent_tasks_local_only_final BEFORE UPDATE OF local_only ON agent_tasks
WHEN old.local_only = 1 AND new.local_only = 0
BEGIN
    SELECT RAISE(ABORT, 'a local-only task stays local-only');
END;

CREATE TRIGGER memories_local_only_final BEFORE UPDATE OF local_only ON memories
WHEN old.local_only = 1 AND new.local_only = 0
BEGIN
    SELECT RAISE(ABORT, 'a local-only memory stays local-only');
END;

-- A task in a local-only conversation is local-only.
CREATE TRIGGER agent_tasks_local_only_from_session AFTER INSERT ON agent_tasks
WHEN new.local_only = 0
     AND EXISTS (SELECT 1 FROM memory_sessions s WHERE s.id = new.session_id AND s.local_only = 1)
BEGIN
    UPDATE agent_tasks SET local_only = 1 WHERE id = new.id;
END;

-- A local-only task's results are used by its conversation: that becomes local-only too.
CREATE TRIGGER agent_tasks_local_only_new AFTER INSERT ON agent_tasks
WHEN new.local_only = 1
BEGIN
    UPDATE memory_sessions SET local_only = 1 WHERE id = new.session_id AND local_only = 0;
END;

CREATE TRIGGER agent_tasks_local_only_set AFTER UPDATE OF local_only ON agent_tasks
WHEN new.local_only = 1 AND old.local_only = 0
BEGIN
    UPDATE memory_sessions SET local_only = 1 WHERE id = new.session_id AND local_only = 0;
    UPDATE memories SET local_only = 1
    WHERE local_only = 0 AND (
        task_id = new.id
        OR id IN (SELECT ms.memory_id FROM memory_sources ms
                  JOIN archive_events e ON e.id = ms.archive_event_id
                  WHERE e.task_id = new.id));
END;

CREATE TRIGGER memory_sessions_local_only_set AFTER UPDATE OF local_only ON memory_sessions
WHEN new.local_only = 1 AND old.local_only = 0
BEGIN
    -- Tasks still running in it may read the conversation again.
    UPDATE agent_tasks SET local_only = 1 WHERE session_id = new.id AND local_only = 0;
    UPDATE memories SET local_only = 1
    WHERE local_only = 0 AND (
        session_id = new.id
        OR id IN (SELECT ms.memory_id FROM memory_sources ms
                  JOIN archive_events e ON e.id = ms.archive_event_id
                  WHERE e.session_id = new.id));
END;

CREATE TRIGGER memories_local_only_new AFTER INSERT ON memories
WHEN new.local_only = 0 AND (
        EXISTS (SELECT 1 FROM memory_sessions s WHERE s.id = new.session_id AND s.local_only = 1)
     OR EXISTS (SELECT 1 FROM agent_tasks t WHERE t.id = new.task_id AND t.local_only = 1))
BEGIN
    UPDATE memories SET local_only = 1 WHERE id = new.id;
END;

CREATE TRIGGER memory_sources_local_only AFTER INSERT ON memory_sources
WHEN EXISTS (SELECT 1 FROM memories m WHERE m.id = new.source_memory_id AND m.local_only = 1)
  OR EXISTS (SELECT 1 FROM archive_events e
             LEFT JOIN memory_sessions s ON s.id = e.session_id
             LEFT JOIN agent_tasks t ON t.id = e.task_id
             WHERE e.id = new.archive_event_id AND (s.local_only = 1 OR t.local_only = 1))
BEGIN
    UPDATE memories SET local_only = 1 WHERE id = new.memory_id AND local_only = 0;
END;
