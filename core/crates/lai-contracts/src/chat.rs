//! Chat sessions persisted in the memory tables (`memory_sessions` / `memory_items`).

use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum ChatRole {
        User = "user",
        Assistant = "assistant",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRecord {
    pub id: i64,
    pub session_id: Uuid,
    pub role: ChatRole,
    pub content: String,
    pub created_at: Timestamp,
    #[serde(default)]
    pub token_count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionInfo {
    pub id: Uuid,
    pub title: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub message_count: i64,
    /// This conversation never goes to a cloud model: the user marked it, or screen, account or
    /// other private content came into it. Set once, never taken back.
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryStats {
    pub sessions: i64,
    pub messages: i64,
    pub database_bytes: i64,
    pub oldest_message_at: Option<Timestamp>,
}

#[async_trait]
pub trait ChatStore: Send + Sync {
    async fn create_session(&self, title: Option<String>) -> LaiResult<ChatSessionInfo>;
    async fn session(&self, session_id: Uuid) -> LaiResult<Option<ChatSessionInfo>>;
    async fn latest_session(&self) -> LaiResult<Option<ChatSessionInfo>>;
    async fn append(
        &self,
        session_id: Uuid,
        role: ChatRole,
        content: String,
        token_count: i64,
    ) -> LaiResult<ChatRecord>;
    /// Most recent `limit` messages, oldest first.
    async fn history(
        &self,
        session_id: Uuid,
        limit: i64,
        live_only: bool,
    ) -> LaiResult<Vec<ChatRecord>>;
    async fn stats(&self) -> LaiResult<MemoryStats>;
    async fn set_token_counts(&self, counts: HashMap<i64, i64>) -> LaiResult<()>;
    async fn retire(&self, session_id: Uuid, up_to_item: i64) -> LaiResult<i64>;
    async fn sessions(&self, limit: i64) -> LaiResult<Vec<ChatSessionInfo>>;
    /// Whether anything at all refers to the session beyond its row: messages, archived events,
    /// agent tasks, memories or summaries. A store that cannot tell answers from `message_count`.
    async fn has_activity(&self, session_id: Uuid) -> LaiResult<bool> {
        Ok(self
            .session(session_id)
            .await?
            .is_some_and(|s| s.message_count > 0))
    }
    /// Keep the conversation on this Mac from now on (one way). Memories taken from it follow.
    async fn mark_local_only(&self, session_id: Uuid) -> LaiResult<()>;
    /// Give an untitled conversation a title; `false` when it has one already (or is gone).
    async fn set_auto_title(&self, session_id: Uuid, title: String) -> LaiResult<bool>;
    /// `None` if there is no such session.
    async fn rename_session(
        &self,
        session_id: Uuid,
        title: Option<String>,
    ) -> LaiResult<Option<ChatSessionInfo>>;
}
