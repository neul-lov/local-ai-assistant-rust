//! Lifecycle contract implemented by every long-lived core component.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::errors::LaiResult;

crate::str_enum! {
    pub enum ComponentState {
        Created = "created",
        Starting = "starting",
        Running = "running",
        Stopping = "stopping",
        Stopped = "stopped",
        Failed = "failed",
    }
}

/// Result of a component's own health probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    pub healthy: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

impl HealthCheck {
    pub fn ok() -> Self {
        Self {
            healthy: true,
            detail: None,
        }
    }
    pub fn ok_with(detail: impl Into<String>) -> Self {
        Self {
            healthy: true,
            detail: Some(detail.into()),
        }
    }
    pub fn failing(detail: impl Into<String>) -> Self {
        Self {
            healthy: false,
            detail: Some(detail.into()),
        }
    }
}

/// Health of a component as seen by the lifecycle manager.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentHealth {
    pub name: String,
    pub state: ComponentState,
    pub healthy: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

crate::str_enum! {
    pub enum OverallHealth {
        Ok = "ok",
        Degraded = "degraded",
        Failing = "failing",
    }
}

/// A unit started and stopped by the lifecycle manager.
///
/// `start` must either fully succeed or fail (leaving nothing running); `stop` must be idempotent
/// and must not fail for an already-stopped component.
#[async_trait]
pub trait Component: Send + Sync {
    fn name(&self) -> &str;
    async fn start(&self) -> LaiResult<()>;
    async fn stop(&self) -> LaiResult<()>;
    async fn check_health(&self) -> HealthCheck;
}
