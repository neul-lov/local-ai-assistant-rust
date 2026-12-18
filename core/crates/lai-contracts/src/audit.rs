//! Audit trail contracts. The audit log is append-only and never contains secrets.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, Timestamp};
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum AuditOutcome {
        Success = "success",
        Failure = "failure",
        Denied = "denied",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditEvent {
    /// `^[a-z0-9_.]+$`, 1..=128 characters.
    pub event_type: String,
    pub actor: String,
    pub outcome: AuditOutcome,
    #[serde(default = "Timestamp::now")]
    pub occurred_at: Timestamp,
    #[serde(default)]
    pub request_id: Option<Uuid>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub details: JsonMap,
}

impl AuditEvent {
    pub fn new(event_type: &str, actor: &str, outcome: AuditOutcome) -> Self {
        Self {
            event_type: event_type.to_string(),
            actor: actor.to_string(),
            outcome,
            occurred_at: Timestamp::now(),
            request_id: None,
            session_id: None,
            details: JsonMap::new(),
        }
    }

    pub fn with_details(mut self, details: JsonMap) -> Self {
        self.details = details;
        self
    }

    pub fn with_request(mut self, request_id: Option<Uuid>) -> Self {
        self.request_id = request_id;
        self
    }

    /// The constraints Pydantic enforced on the model.
    pub fn validate(&self) -> Result<(), String> {
        let ok_type = !self.event_type.is_empty()
            && self.event_type.len() <= 128
            && self
                .event_type
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.');
        if !ok_type {
            return Err(format!("invalid audit event_type {:?}", self.event_type));
        }
        if self.actor.is_empty() || self.actor.chars().count() > 128 {
            return Err("invalid audit actor".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditRecord {
    pub id: i64,
    pub event_type: String,
    pub actor: String,
    pub outcome: AuditOutcome,
    pub occurred_at: Timestamp,
    pub request_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub details: JsonMap,
}

#[async_trait]
pub trait AuditSink: Send + Sync {
    async fn record(&self, event: AuditEvent) -> LaiResult<()>;
}

#[async_trait]
pub trait AuditReader: Send + Sync {
    async fn recent(&self, limit: i64, event_type: Option<String>) -> LaiResult<Vec<AuditRecord>>;
}
