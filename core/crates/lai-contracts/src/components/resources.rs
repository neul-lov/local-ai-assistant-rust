//! Resource Governor: enforces the strict model-memory budget (default and maximum 15 GB).
//!
//! Reservations are made from *estimates* before memory is committed; the engine's *measured*
//! footprint is reported alongside so the two can be compared.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::components::governor::GovernorState;
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum ResourceKind {
        ModelWeights = "model_weights",
        KvCache = "kv_cache",
        EngineOverhead = "engine_overhead",
        Inference = "inference",
        Browser = "browser",
        ScreenCapture = "screen_capture",
        Other = "other",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceReservationRequest {
    /// 1..=128 characters.
    pub owner: String,
    pub kind: ResourceKind,
    /// Greater than 0.
    pub memory_bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLease {
    pub id: Uuid,
    pub owner: String,
    pub kind: ResourceKind,
    pub memory_bytes: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemMemory {
    pub total_bytes: i64,
    pub available_bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSnapshot {
    pub budget_bytes: i64,
    pub hard_cap_bytes: i64,
    pub reserved_bytes: i64,
    pub measured_model_bytes: Option<i64>,
    pub system_total_bytes: i64,
    pub system_available_bytes: i64,
    pub leases: Vec<ResourceLease>,
    /// Phase 8: the system Resource Governor (pressure level, signals, policy in force).
    pub governor: GovernorState,
}

pub trait SystemMemoryProbe: Send + Sync {
    fn system_memory(&self) -> SystemMemory;
}

#[async_trait]
pub trait ResourceGovernor: Send + Sync {
    /// Reserve all-or-nothing; `MemoryCapExceeded` if the budget would be exceeded.
    async fn reserve(
        &self,
        requests: Vec<ResourceReservationRequest>,
    ) -> LaiResult<Vec<ResourceLease>>;
    async fn release(&self, lease_ids: Vec<Uuid>) -> LaiResult<()>;
    async fn snapshot(&self) -> LaiResult<ResourceSnapshot>;
}
