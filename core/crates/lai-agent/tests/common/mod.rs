//! In-memory fakes shared by the integration tests: audit log, permission grants, an agent store
//! with the SQLite store's rules (agent_store.py), a memory store, a scripted language model and a
//! scripted browser worker host.

#![allow(dead_code)]

pub mod browser_host;
pub mod memstore;
pub mod scripted_lm;

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditSink};
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::agent_core::{
    AgentPhase, AgentStepRecord, AgentStore, AgentTaskDetail, AgentTaskRecord, AgentTaskStatus,
    StatusChange, StepStatus,
};
use lai_contracts::components::permissions::{PermissionGrant, PermissionGrantStore};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::JsonValue;

#[allow(unused_imports)]
pub use scripted_lm::{Event, Reply, ScriptedLm};

// --------------------------------------------------------------------------- audit

#[derive(Default)]
pub struct MemAudit {
    pub events: Mutex<Vec<AuditEvent>>,
}

impl MemAudit {
    pub fn types(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.event_type.clone())
            .collect()
    }

    pub fn of_type(&self, event_type: &str) -> Vec<AuditEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_type == event_type)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl AuditSink for MemAudit {
    async fn record(&self, event: AuditEvent) -> LaiResult<()> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

// --------------------------------------------------------------------------- permission grants

#[derive(Default)]
pub struct MemGrants {
    pub grants: Mutex<Vec<PermissionGrant>>,
}

#[async_trait]
impl PermissionGrantStore for MemGrants {
    async fn add(&self, grant: PermissionGrant) -> LaiResult<()> {
        self.grants.lock().unwrap().push(grant);
        Ok(())
    }

    async fn remove(&self, grant_id: Uuid) -> LaiResult<bool> {
        let mut grants = self.grants.lock().unwrap();
        let before = grants.len();
        grants.retain(|g| g.id != grant_id);
        Ok(grants.len() != before)
    }

    async fn list(&self) -> LaiResult<Vec<PermissionGrant>> {
        Ok(self.grants.lock().unwrap().clone())
    }
}

// --------------------------------------------------------------------------- agent store

#[derive(Default)]
struct AgentState {
    tasks: HashMap<Uuid, AgentTaskRecord>,
    steps: HashMap<Uuid, Vec<AgentStepRecord>>,
}

/// The SQLite agent store's rules (agent_store.py) in memory: terminal statuses are final, a
/// plan step counts a step, an execute step counts a tool call, recovery interrupts.
#[derive(Default)]
pub struct MemAgentStore {
    state: Mutex<AgentState>,
}

fn not_found(task_id: Uuid) -> LaiError {
    LaiError::not_found("agent task not found").detail("task_id", task_id.to_string())
}

#[async_trait]
impl AgentStore for MemAgentStore {
    async fn create(
        &self,
        session_id: Option<Uuid>,
        goal: String,
        allowed_tools: Vec<String>,
        max_steps: i64,
        requested_by: String,
        scheduler_run_id: Option<Uuid>,
    ) -> LaiResult<AgentTaskRecord> {
        let now = utc_now();
        {
            let state = self.state.lock().unwrap();
            if let Some(run_id) = scheduler_run_id {
                if state
                    .tasks
                    .values()
                    .any(|t| t.scheduler_run_id == Some(run_id))
                {
                    return Err(LaiError::conflict(
                        "an agent task already exists for this scheduled run",
                    )
                    .detail("scheduler_run_id", run_id.to_string()));
                }
            }
        }
        let record = AgentTaskRecord {
            id: Uuid::new_v4(),
            session_id,
            goal,
            status: AgentTaskStatus::Queued,
            allowed_tools,
            max_steps,
            step_count: 0,
            tool_calls: 0,
            tainted: false,
            answer: None,
            error_code: None,
            error: None,
            requested_by,
            resume_count: 0,
            created_at: now,
            updated_at: now,
            finished_at: None,
            scheduler_run_id,
            local_only: false,
        };
        self.state
            .lock()
            .unwrap()
            .tasks
            .insert(record.id, record.clone());
        Ok(record)
    }

    async fn get(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskRecord>> {
        Ok(self.state.lock().unwrap().tasks.get(&task_id).cloned())
    }

    async fn find_by_scheduler_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .tasks
            .values()
            .find(|t| t.scheduler_run_id == Some(scheduler_run_id))
            .map(|t| t.id))
    }

    async fn detail(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskDetail>> {
        let state = self.state.lock().unwrap();
        Ok(state.tasks.get(&task_id).map(|task| AgentTaskDetail {
            task: task.clone(),
            steps: state.steps.get(&task_id).cloned().unwrap_or_default(),
        }))
    }

    async fn list(
        &self,
        statuses: Option<Vec<AgentTaskStatus>>,
        limit: i64,
    ) -> LaiResult<Vec<AgentTaskRecord>> {
        let state = self.state.lock().unwrap();
        let mut out: Vec<AgentTaskRecord> = state
            .tasks
            .values()
            .filter(|t| {
                statuses
                    .as_ref()
                    .map_or(true, |s| s.is_empty() || s.contains(&t.status))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn set_status(
        &self,
        task_id: Uuid,
        status: AgentTaskStatus,
        change: StatusChange,
    ) -> LaiResult<AgentTaskRecord> {
        let mut state = self.state.lock().unwrap();
        let task = state
            .tasks
            .get_mut(&task_id)
            .ok_or_else(|| not_found(task_id))?;
        if !task.status.is_terminal() {
            let now = utc_now();
            task.status = status;
            if change.answer.is_some() {
                task.answer = change.answer;
            }
            task.error_code = change.error_code;
            task.error = change.error.map(|e| e.chars().take(2000).collect());
            task.resume_count += i64::from(change.resumed);
            task.updated_at = now;
            task.finished_at = status.is_terminal().then_some(now);
        }
        Ok(task.clone())
    }

    async fn mark_local_only(&self, task_id: Uuid) -> LaiResult<()> {
        if let Some(task) = self.state.lock().unwrap().tasks.get_mut(&task_id) {
            task.local_only = true;
        }
        Ok(())
    }

    async fn mark_tainted(&self, task_id: Uuid) -> LaiResult<()> {
        if let Some(task) = self.state.lock().unwrap().tasks.get_mut(&task_id) {
            task.tainted = true;
            task.updated_at = utc_now();
        }
        Ok(())
    }

    async fn begin_step(
        &self,
        task_id: Uuid,
        phase: AgentPhase,
        tool: Option<String>,
        arguments: JsonValue,
    ) -> LaiResult<i64> {
        let now = utc_now();
        let mut state = self.state.lock().unwrap();
        let steps = state.steps.entry(task_id).or_default();
        let seq = steps.iter().map(|s| s.seq).max().unwrap_or(0) + 1;
        steps.push(AgentStepRecord {
            task_id,
            seq,
            phase,
            status: StepStatus::Started,
            tool,
            arguments,
            output: JsonValue::Null,
            error_code: None,
            started_at: now,
            finished_at: None,
        });
        if let Some(task) = state.tasks.get_mut(&task_id) {
            match phase {
                AgentPhase::Plan => task.step_count += 1,
                AgentPhase::Execute => task.tool_calls += 1,
                _ => {}
            }
            task.updated_at = now;
        }
        Ok(seq)
    }

    async fn finish_step(
        &self,
        task_id: Uuid,
        seq: i64,
        status: StepStatus,
        output: JsonValue,
        error_code: Option<String>,
    ) -> LaiResult<()> {
        let mut state = self.state.lock().unwrap();
        if let Some(step) = state
            .steps
            .get_mut(&task_id)
            .and_then(|steps| steps.iter_mut().find(|s| s.seq == seq))
        {
            step.status = status;
            step.output = output;
            step.error_code = error_code;
            step.finished_at = Some(utc_now());
        }
        Ok(())
    }

    async fn recover(&self) -> LaiResult<(i64, i64)> {
        let now: Timestamp = utc_now();
        let mut state = self.state.lock().unwrap();
        let mut steps = 0;
        for step in state.steps.values_mut().flatten() {
            if step.status == StepStatus::Started {
                step.status = StepStatus::UnknownOutcome;
                step.finished_at = Some(now);
                step.error_code = Some("INTERRUPTED".into());
                steps += 1;
            }
        }
        let mut tasks = 0;
        for task in state.tasks.values_mut() {
            if matches!(
                task.status,
                AgentTaskStatus::Queued
                    | AgentTaskStatus::Running
                    | AgentTaskStatus::WaitingApproval
            ) {
                task.status = AgentTaskStatus::Interrupted;
                task.updated_at = now;
                tasks += 1;
            }
        }
        Ok((tasks, steps))
    }
}
