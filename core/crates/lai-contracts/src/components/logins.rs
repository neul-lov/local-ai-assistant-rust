//! Website sign-ins: accounts the user signs in to in a visible Chromium window, so that agent
//! tasks can (with approval) open those sites signed in.
//!
//! * The password is kept only in the macOS Keychain (encrypted by macOS). It is read in one place,
//!   when the user presses Sign in, and goes only to the sign-in window. No IPC answer, tool
//!   result, log or database row ever holds it, so the AI cannot see it.
//! * The session cookies a sign-in leaves behind are kept in the Keychain as well. A task that may
//!   use the sign-in gets them inside its own browser context; tools never return them.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::accounts::KEYCHAIN_SERVICE_PREFIX;
use crate::base::Timestamp;
use crate::errors::LaiResult;

/// Keychain item names inside a sign-in's services.
pub const PASSWORD_ITEM: &str = "password";
pub const SESSION_ITEM: &str = "session";
/// Most sign-ins that can be saved.
pub const MAX_LOGINS: usize = 50;
/// The sign-in window closes by itself after this long.
pub const LOGIN_WINDOW_TIMEOUT_SECONDS: f64 = 900.0;

/// The Keychain service of a sign-in's password.
pub fn password_service(id: Uuid) -> String {
    format!("{KEYCHAIN_SERVICE_PREFIX}login.{id}")
}

/// The Keychain service of a sign-in's session cookies.
pub fn session_service(id: Uuid) -> String {
    format!("{KEYCHAIN_SERVICE_PREFIX}session.{id}")
}

/// One saved website sign-in (database row and IPC). Never holds the password or a cookie.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteLogin {
    pub id: Uuid,
    /// The name the user (and the assistant) calls it by, e.g. `GitHub`.
    pub name: String,
    /// The sign-in page.
    pub login_url: String,
    /// The origin of `login_url`: the only one the password is ever filled into.
    pub origin: String,
    pub username: String,
    /// A password is saved in the Keychain.
    pub has_password: bool,
    /// Agent tasks may ask to use this sign-in (each task still needs the user's approval).
    pub agent_access: bool,
    /// When the saved session was made (`None`: not signed in).
    pub signed_in_at: Option<Timestamp>,
    pub last_used_at: Option<Timestamp>,
    pub created_at: Timestamp,
}

/// The sign-in rows (SQLite, no secrets).
#[async_trait]
pub trait SiteLoginStore: Send + Sync {
    async fn list(&self) -> LaiResult<Vec<SiteLogin>>;
    async fn get(&self, id: Uuid) -> LaiResult<Option<SiteLogin>>;
    async fn insert(&self, login: &SiteLogin) -> LaiResult<()>;
    /// Change an existing row; `false` when it is gone.
    async fn update(&self, login: &SiteLogin) -> LaiResult<bool>;
    async fn delete(&self, id: Uuid) -> LaiResult<bool>;
}
