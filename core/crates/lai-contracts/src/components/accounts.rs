//! Account Hub: external accounts (Gmail, Google Calendar) and their providers.
//!
//! Credentials live in the macOS Keychain; only opaque Keychain references are stored elsewhere.
//! SQLite never contains tokens.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum AccountProvider {
        Google = "google",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub id: Uuid,
    pub provider: AccountProvider,
    pub display_name: String,
    pub email: String,
    pub keychain_service: String,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailMessageSummary {
    pub id: String,
    pub thread_id: String,
    pub sender: String,
    pub subject: String,
    pub snippet: String,
    pub received_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutgoingMail {
    /// At least one recipient.
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalendarEvent {
    pub id: String,
    pub title: String,
    pub start: Timestamp,
    pub end: Timestamp,
    #[serde(default)]
    pub location: Option<String>,
}

#[async_trait]
pub trait AccountHub: Send + Sync {
    async fn list_accounts(&self) -> LaiResult<Vec<Account>>;
    async fn link_account(&self, provider: AccountProvider) -> LaiResult<Account>;
    async fn unlink_account(&self, account_id: Uuid) -> LaiResult<()>;
}

#[async_trait]
pub trait MailProvider: Send + Sync {
    async fn search(
        &self,
        account_id: Uuid,
        query: &str,
        limit: i64,
    ) -> LaiResult<Vec<MailMessageSummary>>;
    async fn send(&self, account_id: Uuid, mail: OutgoingMail) -> LaiResult<String>;
}

#[async_trait]
pub trait CalendarProvider: Send + Sync {
    async fn events(
        &self,
        account_id: Uuid,
        start: Timestamp,
        end: Timestamp,
    ) -> LaiResult<Vec<CalendarEvent>>;
    async fn create_event(
        &self,
        account_id: Uuid,
        event: CalendarEvent,
    ) -> LaiResult<CalendarEvent>;
}
