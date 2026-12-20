//! Context Lifecycle Manager contracts: token accounting of the live context and consolidation
//! runs.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::LaiResult;

/// The live context never exceeds this many tokens, whatever the model supports.
pub const ACTIVE_CONTEXT_HARD_LIMIT: i64 = 100_000;

crate::str_enum! {
    pub enum ContextLevel {
        Ok = "ok",
        /// 70-75 %: consolidate in the background after this turn.
        Prepare = "prepare",
        /// 85-90 %: consolidate before generating the reply.
        Urgent = "urgent",
        /// Would not fit even after consolidation.
        Over = "over",
    }
}

/// Tokens per part of the prompt, measured with the loaded model's tokenizer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBreakdown {
    pub system: i64,
    pub summary: i64,
    pub handoff: i64,
    pub memories: i64,
    pub tools: i64,
    pub history: i64,
    pub input: i64,
    pub reserve: i64,
    /// The untrusted `<screen>` section (Phase 5).
    pub screen: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextStatus {
    pub session_id: Uuid,
    pub generation: i64,
    pub model_id: Option<String>,
    pub prompt_tokens: i64,
    pub reserve_tokens: i64,
    pub used_tokens: i64,
    pub limit_tokens: i64,
    pub prepare_tokens: i64,
    pub urgent_tokens: i64,
    pub level: ContextLevel,
    pub live_messages: i64,
    pub breakdown: ContextBreakdown,
    pub growth_per_turn: i64,
    #[serde(default)]
    pub open_run: Option<ConsolidationRunInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveItem {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub token_count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryRecord {
    pub generation: i64,
    pub content: String,
    pub token_count: i64,
    pub covers_to_item: i64,
    pub created_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRecord {
    pub generation: i64,
    pub content: String,
    pub open_tasks: Vec<JsonValue>,
    pub created_at: Timestamp,
}

crate::str_enum! {
    pub enum ConsolidationStage {
        Started = "started",
        RawPreserved = "raw_preserved",
        TaskSnapshotted = "task_snapshotted",
        Extracted = "extracted",
        Validated = "validated",
        Committed = "committed",
        ContextVerified = "context_verified",
        Completed = "completed",
        Failed = "failed",
    }
}

pub const STAGE_ORDER: &[ConsolidationStage] = &[
    ConsolidationStage::Started,
    ConsolidationStage::RawPreserved,
    ConsolidationStage::TaskSnapshotted,
    ConsolidationStage::Extracted,
    ConsolidationStage::Validated,
    ConsolidationStage::Committed,
    ConsolidationStage::ContextVerified,
    ConsolidationStage::Completed,
];

impl ConsolidationStage {
    /// Position in [`STAGE_ORDER`] (`None` for `failed`).
    pub fn order(&self) -> Option<usize> {
        STAGE_ORDER.iter().position(|s| s == self)
    }
}

crate::str_enum! {
    pub enum ConsolidationTrigger {
        Prepare = "prepare",
        Urgent = "urgent",
        Manual = "manual",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationRunInfo {
    pub id: Uuid,
    pub session_id: Uuid,
    pub generation: i64,
    pub trigger: ConsolidationTrigger,
    pub stage: ConsolidationStage,
    pub retire_to_item: i64,
    pub tokens_before: i64,
    pub tokens_after: Option<i64>,
    pub state: JsonMap,
    pub attempts: i64,
    pub error: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationReport {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub stage: ConsolidationStage,
    pub generation_closed: Option<i64>,
    pub generation_opened: Option<i64>,
    pub retired_messages: i64,
    pub tokens_before: i64,
    pub tokens_after: Option<i64>,
    pub memories_created: i64,
    pub memories_merged: i64,
    pub memories_conflicting: i64,
    pub memories_rejected: i64,
    pub resumed: bool,
    pub fallback_summary: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Keyword arguments of [`ContextStore::update_run`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunUpdate {
    pub stage: Option<ConsolidationStage>,
    pub state: Option<JsonMap>,
    pub tokens_after: Option<i64>,
    pub error: Option<String>,
    pub attempt: bool,
}

#[async_trait]
pub trait ContextStore: Send + Sync {
    /// The live generation of the session (opens generation 1 the first time).
    async fn active_generation(&self, session_id: Uuid) -> LaiResult<i64>;
    async fn live_items(&self, session_id: Uuid) -> LaiResult<Vec<LiveItem>>;
    async fn items_through(&self, session_id: Uuid, last_item: i64) -> LaiResult<Vec<LiveItem>>;
    async fn latest_summary(&self, session_id: Uuid) -> LaiResult<Option<SummaryRecord>>;
    async fn latest_handoff(&self, session_id: Uuid) -> LaiResult<Option<HandoffRecord>>;
    async fn run_summaries(
        &self,
        run_id: Uuid,
    ) -> LaiResult<(Option<SummaryRecord>, Option<HandoffRecord>)>;
    async fn open_run(&self, session_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>>;
    async fn open_runs(&self) -> LaiResult<Vec<ConsolidationRunInfo>>;
    async fn run(&self, run_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>>;
    async fn create_run(
        &self,
        session_id: Uuid,
        generation: i64,
        trigger: ConsolidationTrigger,
        retire_to_item: i64,
        tokens_before: i64,
    ) -> LaiResult<ConsolidationRunInfo>;
    async fn update_run(&self, run_id: Uuid, update: RunUpdate) -> LaiResult<ConsolidationRunInfo>;
    /// Atomically retire the run's messages, close its generation and open the next one.
    ///
    /// Returns (retired messages, closed generation, opened generation). Idempotent.
    async fn complete_run(&self, run_id: Uuid) -> LaiResult<(i64, i64, i64)>;
    async fn fail_run(&self, run_id: Uuid, error: &str) -> LaiResult<()>;
}
