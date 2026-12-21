-- 0008: Phase 7 (Rust core only) — durable link from a scheduled `agent_goal` run to the agent
-- task it created.
--
-- `scheduler_run_id` is written in the same INSERT that creates the agent task row, so a crash
-- between creating the agent task and writing its id back to `scheduled_task_runs.agent_task_id`
-- still finds (and resumes) the existing agent task after a restart instead of spawning a
-- duplicate. The partial unique index allows at most one agent task per scheduled run.

ALTER TABLE agent_tasks ADD COLUMN scheduler_run_id TEXT
    CHECK (scheduler_run_id IS NULL OR length(scheduler_run_id) = 36);

CREATE UNIQUE INDEX idx_agent_tasks_scheduler_run
    ON agent_tasks (scheduler_run_id) WHERE scheduler_run_id IS NOT NULL;
