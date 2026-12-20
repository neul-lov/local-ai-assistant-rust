//! Account Hub (Phase 6): linked Google accounts, OAuth 2.0 with PKCE over a 127.0.0.1 loopback
//! redirect, and the Gmail / Calendar operations the agent tools use.
//!
//! Tokens are [`Secret`]s: they cannot be serialized, their `Debug` is redacted, and they are kept
//! only in the macOS Keychain (refresh token, through the native helper) and in the core's memory
//! (short-lived access token). SQLite holds the account row (email, scopes, times) and the Keychain
//! service name, never a token; IPC payloads and logs never carry one.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::LaiResult;

/// Keychain services of linked accounts all start with this; the helper refuses any other.
pub const KEYCHAIN_SERVICE_PREFIX: &str = "com.localaiassistant.accounts.";
/// Keychain account name of the refresh token inside an account's service.
pub const REFRESH_TOKEN_ITEM: &str = "refresh_token";
/// A link must be completed within this time.
pub const LINK_TIMEOUT_SECONDS: f64 = 600.0;
/// Loopback requests carrying another link's `state` are ignored; after this many, the link is
/// abandoned (so a local process cannot end or indefinitely occupy it with one wrong request).
pub const MAX_BAD_CALLBACK_REQUESTS: usize = 20;

pub const SCOPE_OPENID: &str = "openid";
pub const SCOPE_EMAIL: &str = "email";
pub const SCOPE_GMAIL_READ: &str = "https://www.googleapis.com/auth/gmail.readonly";
pub const SCOPE_GMAIL_SEND: &str = "https://www.googleapis.com/auth/gmail.send";
pub const SCOPE_CALENDAR_READ: &str = "https://www.googleapis.com/auth/calendar.events.readonly";
pub const SCOPE_CALENDAR_WRITE: &str = "https://www.googleapis.com/auth/calendar.events";

/// The smallest scope set for the current `accounts.read_only` setting.
pub fn google_scopes(read_only: bool) -> Vec<String> {
    let mut scopes = vec![SCOPE_OPENID, SCOPE_EMAIL, SCOPE_GMAIL_READ];
    if read_only {
        scopes.push(SCOPE_CALENDAR_READ);
    } else {
        scopes.extend([SCOPE_GMAIL_SEND, SCOPE_CALENDAR_WRITE]);
    }
    scopes.into_iter().map(str::to_string).collect()
}

/// The Keychain service of one account.
pub fn keychain_service(account_id: Uuid) -> String {
    format!("{KEYCHAIN_SERVICE_PREFIX}{account_id}")
}

crate::str_enum! {
    pub enum AccountProvider {
        Google = "google",
    }
}

crate::str_enum! {
    pub enum AccountStatus {
        /// A refresh token is in the Keychain and the last refresh worked (or was not needed yet).
        Linked = "linked",
        /// Google refused the refresh token (revoked or expired): link the account again.
        NeedsRelink = "needs_relink",
    }
}

/// A token or other credential. Never serialized; `Debug` shows nothing of it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for the one place that needs it (an HTTP header or the Keychain).
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// What a token endpoint returned.
#[derive(Clone, Debug)]
pub struct TokenSet {
    pub access_token: Secret,
    /// Google sends one on the first consent (and may rotate it on refresh).
    pub refresh_token: Option<Secret>,
    pub expires_in: i64,
    /// Space-separated granted scopes (empty when the endpoint did not say).
    pub scope: String,
}

/// A stored account row (no token).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRecord {
    pub id: Uuid,
    pub provider: AccountProvider,
    pub email: String,
    pub display_name: Option<String>,
    pub scopes: Vec<String>,
    pub keychain_service: String,
    pub status: AccountStatus,
    pub linked_at: Timestamp,
    pub last_refreshed_at: Option<Timestamp>,
    pub last_error: Option<String>,
}

/// An account as the UI sees it (IPC). Never holds a token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountInfo {
    pub id: Uuid,
    pub provider: AccountProvider,
    pub email: String,
    pub display_name: Option<String>,
    pub scopes: Vec<String>,
    pub status: AccountStatus,
    /// The granted scopes allow sending mail and changing events (still subject to
    /// `accounts.read_only` and a confirmed approval per action).
    pub can_write: bool,
    pub linked_at: Timestamp,
    pub last_refreshed_at: Option<Timestamp>,
    /// When the access token in the core's memory expires (`None` when none is held).
    pub access_expires_at: Option<Timestamp>,
    pub last_error: Option<String>,
}

impl AccountRecord {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    /// Whether every write scope (mail send and calendar write) was granted.
    pub fn can_write(&self) -> bool {
        self.has_scope(SCOPE_GMAIL_SEND) && self.has_scope(SCOPE_CALENDAR_WRITE)
    }

    pub fn info(&self, access_expires_at: Option<Timestamp>) -> AccountInfo {
        AccountInfo {
            id: self.id,
            provider: self.provider,
            email: self.email.clone(),
            display_name: self.display_name.clone(),
            scopes: self.scopes.clone(),
            status: self.status,
            can_write: self.can_write(),
            linked_at: self.linked_at,
            last_refreshed_at: self.last_refreshed_at,
            access_expires_at,
            last_error: self.last_error.clone(),
        }
    }
}

// ------------------------------------------------------------------ mail and calendar data

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailMessageSummary {
    pub id: String,
    pub thread_id: String,
    pub sender: String,
    pub subject: String,
    pub snippet: String,
    /// RFC 3339, when Google reports it.
    pub received_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailMessage {
    pub id: String,
    pub thread_id: String,
    pub sender: String,
    pub to: String,
    pub subject: String,
    pub received_at: Option<String>,
    /// Plain-text body, bounded.
    pub body: String,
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
    pub start: String,
    pub end: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCalendarEvent {
    pub title: String,
    /// RFC 3339 with offset.
    pub start: String,
    pub end: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

// ------------------------------------------------------------------ ports

/// Keychain access (the native helper). Services outside [`KEYCHAIN_SERVICE_PREFIX`] are refused.
#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn put(&self, service: &str, account: &str, secret: &Secret) -> LaiResult<()>;
    async fn get(&self, service: &str, account: &str) -> LaiResult<Option<Secret>>;
    /// Delete every item of `service`; how many were deleted.
    async fn delete_service(&self, service: &str) -> LaiResult<i64>;
}

/// The account rows (SQLite, no tokens).
#[async_trait]
pub trait AccountStore: Send + Sync {
    async fn list(&self) -> LaiResult<Vec<AccountRecord>>;
    async fn get(&self, id: Uuid) -> LaiResult<Option<AccountRecord>>;
    async fn find_by_email(
        &self,
        provider: AccountProvider,
        email: &str,
    ) -> LaiResult<Option<AccountRecord>>;
    async fn upsert(&self, record: &AccountRecord) -> LaiResult<()>;
    /// Change an existing row only; returns `false` (and inserts nothing) when the row is gone.
    async fn update(&self, record: &AccountRecord) -> LaiResult<bool>;
    async fn delete(&self, id: Uuid) -> LaiResult<bool>;
}

/// The OAuth 2.0 endpoints of a provider (Google).
#[async_trait]
pub trait OAuthClient: Send + Sync {
    /// Whether a client id is configured (`accounts.google_client_id` in the config file).
    fn configured(&self) -> bool;
    /// The consent page URL (PKCE S256, offline access). An error when the configured
    /// authorization endpoint is not a usable URL (a link is never started with an empty URL).
    fn authorization_url(
        &self,
        code_challenge: &str,
        state: &str,
        redirect_uri: &str,
        scopes: &[String],
    ) -> LaiResult<String>;
    async fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> LaiResult<TokenSet>;
    async fn refresh(&self, refresh_token: &Secret) -> LaiResult<TokenSet>;
    async fn revoke(&self, token: &Secret) -> LaiResult<()>;
    /// The signed-in user's email and name.
    async fn user_info(&self, access_token: &Secret) -> LaiResult<(String, Option<String>)>;
}

/// The browser's redirect to `http://127.0.0.1:<port>/oauth2callback`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopbackResult {
    Code {
        code: String,
        state: String,
    },
    Denied {
        error: String,
        state: Option<String>,
    },
}

/// One listening loopback socket, for one link.
#[async_trait]
pub trait LoopbackCallback: Send + Sync {
    fn port(&self) -> u16;
    /// Waits for the redirect (at most `timeout_seconds`); the socket is closed afterwards.
    /// A callback whose `state` is not `expected_state` must be ignored (bounded by
    /// [`MAX_BAD_CALLBACK_REQUESTS`]), never end the link.
    async fn wait(&self, timeout_seconds: f64, expected_state: &str) -> LaiResult<LoopbackResult>;
}

#[async_trait]
pub trait LoopbackListener: Send + Sync {
    /// Bind `127.0.0.1` on a free port.
    async fn bind(&self) -> LaiResult<Arc<dyn LoopbackCallback>>;
}

/// Gmail and Calendar REST calls with an access token.
#[async_trait]
pub trait GoogleApi: Send + Sync {
    async fn gmail_search(
        &self,
        token: &Secret,
        query: &str,
        limit: i64,
    ) -> LaiResult<Vec<MailMessageSummary>>;
    async fn gmail_read(&self, token: &Secret, message_id: &str) -> LaiResult<MailMessage>;
    async fn gmail_send(
        &self,
        token: &Secret,
        from: &str,
        mail: &OutgoingMail,
    ) -> LaiResult<String>;
    async fn calendar_events(
        &self,
        token: &Secret,
        time_min: &str,
        time_max: &str,
        limit: i64,
    ) -> LaiResult<Vec<CalendarEvent>>;
    async fn calendar_create(
        &self,
        token: &Secret,
        event: &NewCalendarEvent,
    ) -> LaiResult<CalendarEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_never_show_in_debug() {
        let s = Secret::new("ya29.secret-token");
        assert_eq!(format!("{s:?}"), "Secret(***)");
        let set = TokenSet {
            access_token: s.clone(),
            refresh_token: Some(Secret::new("1//refresh")),
            expires_in: 3599,
            scope: "openid".into(),
        };
        let text = format!("{set:?}");
        assert!(!text.contains("ya29") && !text.contains("1//refresh"));
    }

    #[test]
    fn scopes_are_minimal_for_read_only() {
        let read = google_scopes(true);
        assert!(read.contains(&SCOPE_GMAIL_READ.to_string()));
        assert!(!read
            .iter()
            .any(|s| s == SCOPE_GMAIL_SEND || s == SCOPE_CALENDAR_WRITE));
        let write = google_scopes(false);
        assert!(write.contains(&SCOPE_GMAIL_SEND.to_string()));
        assert!(write.contains(&SCOPE_CALENDAR_WRITE.to_string()));
        assert!(!write.contains(&SCOPE_CALENDAR_READ.to_string()));
        assert!(keychain_service(Uuid::nil()).starts_with(KEYCHAIN_SERVICE_PREFIX));
    }
}
