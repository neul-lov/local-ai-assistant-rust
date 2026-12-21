//! Runs `agent_goal` scheduled tasks through the Agent Core (Phase 7).
//!
//! A scheduled run starts a normal agent task (actor `scheduler`) and waits for its end. The
//! started agent task id is handed back through the `on_started` hook so it is stored on the run
//! row; after a crash the interrupted agent task is resumed (never restarted blindly: steps with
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
        let record = self.agent.start(&request.goal, options).await?;
        on_started(record.id).await;
        let final_record = self.agent.wait(record.id, true).await?;
        Ok(outcome(final_record))
    }

    async fn resume_goal(&self, agent_task_id: Uuid, actor: &str) -> LaiResult<AgentGoalOutcome> {
        let detail = self.agent.get(agent_task_id).await?;
        if detail.task.status.is_resumable() {
            self.agent
                .start_resume(agent_task_id, ResumeOptions::new(actor))
                .await?;
        }
        let record = self.agent.wait(agent_task_id, true).await?;
        Ok(outcome(record))
    }
}
