//! Runs `agent_goal` scheduled tasks through the Agent Core (Phase 7).
//!
//! A scheduled run starts a normal agent task (actor `scheduler`) and waits for its end. The
//! scheduled run id is stored on the agent task row in the same INSERT that creates the task
//! (`StartOptions::scheduler_run_id`), so a crash between creating the task and writing its id
//! back to the run row can still find and resume the existing task after a restart instead of
//! spawning a duplicate. The `on_started` hook writes the id back to the run row; its failure is
//! logged explicitly (the durable link is already on the agent task row).
//!
//! Waiting on a run never cancels its agent task: a core stop leaves it to be interrupted and
//! resumed on the next start. Cancelling the scheduled run (or its runtime limit) cancels the
//! agent task explicitly through `cancel_goal`.
//!
//! After a crash the interrupted agent task is resumed (never restarted blindly: steps with
//! unknown outcome are not repeated), which is the same guarantee Phase 3 gives `agent.resume`.
//! Because a scheduled task runs without a person present, any side-effect tool still needs the
//! user's approval — the approval times out or is denied when no UI is there, so the agent fails
//! safely instead of acting unapproved.

use async_trait::async_trait;
use lai_application::scheduler_service::{
    AgentGoalOutcome, AgentGoalRequest, AgentGoalRunner, AgentStartedHook,
};
use lai_contracts::components::agent_core::AgentTaskRecord;
use lai_contracts::errors::LaiResult;
use uuid::Uuid;

use crate::agent::{AgentService, ResumeOptions, StartOptions};

fn outcome(record: AgentTaskRecord) -> AgentGoalOutcome {
    AgentGoalOutcome {
        agent_task_id: record.id,
        status: record.status.as_str().to_string(),
        answer: record.answer,
        error: record.error,
        error_code: record.error_code,
    }
}

/// [`AgentGoalRunner`] over [`AgentService`].
pub struct AgentSchedulerRunner {
    agent: AgentService,
}

impl AgentSchedulerRunner {
    pub fn new(agent: AgentService) -> Self {
        Self { agent }
    }
}

#[async_trait]
impl AgentGoalRunner for AgentSchedulerRunner {
    async fn run_goal(
        &self,
        request: AgentGoalRequest,
        on_started: AgentStartedHook,
    ) -> LaiResult<AgentGoalOutcome> {
        let mut options = StartOptions::new(request.actor.clone());
        options.session_id = request.session_id;
        options.allowed_tools = request.allowed_tools;
        options.max_steps = request.max_steps;
        options.scheduler_run_id = Some(request.scheduler_run_id);
        let record = self.agent.start(&request.goal, options).await?;
        if let Err(err) = on_started(record.id).await {
            // The link on the agent task row is durable and written atomically with the task, so
            // the run continues; recovery can still find the task by `scheduler_run_id`.
            log::warn!(
                "scheduler.run_link_failed run_id={} agent_task_id={} error={}",
                request.scheduler_run_id,
                record.id,
                err.message
            );
        }
        // Waiting never cancels the task (`cancel_on_exit = false`): if the core stops, the task
        // is interrupted and resumed on the next start. Deliberate stops go through `cancel_goal`.
        let final_record = self.agent.wait(record.id, false).await?;
        Ok(outcome(final_record))
    }

    async fn resume_goal(&self, agent_task_id: Uuid, actor: &str) -> LaiResult<AgentGoalOutcome> {
        let detail = self.agent.get(agent_task_id).await?;
        if detail.task.status.is_resumable() {
            self.agent
                .start_resume(agent_task_id, ResumeOptions::new(actor))
                .await?;
        }
        let record = self.agent.wait(agent_task_id, false).await?;
        Ok(outcome(record))
    }

    async fn cancel_goal(&self, scheduler_run_id: Uuid, actor: &str) -> LaiResult<()> {
        if let Some(agent_task_id) = self.agent.find_by_scheduler_run(scheduler_run_id).await? {
            self.agent.cancel(agent_task_id, actor).await?;
        }
        Ok(())
    }

    async fn agent_task_for_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>> {
        self.agent.find_by_scheduler_run(scheduler_run_id).await
    }
}
