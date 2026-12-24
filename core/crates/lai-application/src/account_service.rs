//! Account Hub (Phase 6): linking Google accounts with OAuth 2.0 PKCE over a 127.0.0.1 loopback
//! redirect, keeping their tokens, and the Gmail and Calendar calls the agent tools make.
//!
//! * **Tokens never leave memory or the Keychain.** The refresh token goes straight from the token
//!   endpoint into the Keychain ([`SecretStore`], one service per account). The access token is
//!   kept only in this service's memory and dropped on unlink, stop and refusal. The database row
//!   ([`AccountRecord`]), IPC payloads, audit events and logs never hold a token.
//! * **Minimal scopes.** A link asks for read scopes only while `accounts.read_only` is on.
//!   Writes need the send/event scopes *and* `accounts.read_only` off; the agent tools add a
//!   fresh, confirmed approval for every write (see `lai-agent`).
//! * **Refresh.** An access token is refreshed a minute before it expires, and once more when
//!   Google answers 401. A refused refresh token (`invalid_grant`) marks the account
//!   `needs_relink` and drops the cached token.
//! * **Unlink** revokes the token at Google (best effort), deletes the account's Keychain items,
//!   the row, the cached token and every permission grant for the account.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use log::warn;
use rand::RngCore;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::Timestamp;
use lai_contracts::components::accounts::{
    google_scopes, keychain_service, AccountInfo, AccountProvider, AccountRecord, AccountStatus,
    AccountStore, CalendarEvent, GoogleApi, LoopbackCallback, LoopbackListener, LoopbackResult,
    MailMessage, MailMessageSummary, NewCalendarEvent, OAuthClient, OutgoingMail, Secret,
    SecretStore, TokenSet, LINK_TIMEOUT_SECONDS, REFRESH_TOKEN_ITEM, SCOPE_CALENDAR_WRITE,
    SCOPE_GMAIL_SEND,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc_payloads::{AccountsLinkStartedPayload, AccountsUnlinkedPayload};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::{json_map, JsonMap};

use crate::screen_service::{Clock, SettingSource};
use crate::util::truthy;

pub const READ_ONLY_KEY: &str = "accounts.read_only";
pub const REQUIRE_SEND_APPROVAL_KEY: &str = "accounts.require_send_approval";
/// `details.reason` values of this service's errors.
pub const REASON_NOT_CONFIGURED: &str = "oauth_not_configured";
pub const REASON_READ_ONLY: &str = "accounts_read_only";
pub const REASON_SCOPE_MISSING: &str = "scope_missing";
pub const REASON_NEEDS_RELINK: &str = "needs_relink";
pub const REASON_CONSENT_DENIED: &str = "consent_denied";
pub const REASON_STATE_MISMATCH: &str = "state_mismatch";
/// Error reasons from the infrastructure (HTTP 401 and a refused grant).
pub const REASON_UNAUTHORIZED: &str = "unauthorized";
pub const REASON_INVALID_GRANT: &str = "invalid_grant";
/// Refresh this long before the access token expires.
const REFRESH_MARGIN_SECONDS: f64 = 60.0;
/// At most this many links may wait for the browser at once.
const MAX_PENDING_LINKS: usize = 3;
/// How often expired links (and their loopback sockets) are swept without a new `begin_link`.
const LINK_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const ACTOR: &str = "accounts";
const LOG_TARGET: &str = "lai_core.application.accounts";

/// The permission resource of an account (grants are per account).
pub fn account_resource(email: &str) -> String {
    format!("google:{}", email.to_ascii_lowercase())
}

fn has_reason(err: &LaiError, reason: &str) -> bool {
    err.details.get("reason").and_then(|v| v.as_str()) == Some(reason)
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

/// RFC 7636 S256: `BASE64URL(SHA256(verifier))`.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// A fresh PKCE verifier (64 characters from 48 random bytes, within RFC 7636's 43..=128).
pub fn pkce_verifier() -> String {
    random_token(48)
}

fn equal_constant_time(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Removes the permission grants of an account (implemented by the permission service).
#[async_trait]
pub trait AccountGrants: Send + Sync {
    async fn revoke_for_resource(&self, resource: &str, actor: &str) -> LaiResult<i64>;
}

#[async_trait]
impl AccountGrants for crate::permissions::PermissionService {
    async fn revoke_for_resource(&self, resource: &str, actor: &str) -> LaiResult<i64> {
        let mut removed = 0;
        for grant in self.list_grants().await? {
            if grant.resource.as_deref() == Some(resource) && self.revoke(grant.id, actor).await? {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

struct LinkSession {
    provider: AccountProvider,
    verifier: Secret,
    state: Secret,
    redirect_uri: String,
    scopes: Vec<String>,
    callback: Arc<dyn LoopbackCallback>,
    expires_at: Timestamp,
}

struct CachedToken {
    token: Secret,
    expires_at: Timestamp,
}

pub struct AccountServiceDeps {
    pub store: Arc<dyn AccountStore>,
    pub secrets: Arc<dyn SecretStore>,
    pub oauth: Arc<dyn OAuthClient>,
    pub google: Arc<dyn GoogleApi>,
    pub loopback: Arc<dyn LoopbackListener>,
    pub grants: Option<Arc<dyn AccountGrants>>,
    pub audit: Arc<dyn AuditSink>,
    pub settings: SettingSource,
    pub clock: Clock,
}

struct Inner {
    deps: AccountServiceDeps,
    /// Links waiting for the browser; `None` is a slot reserved while the loopback socket binds.
    links: Mutex<HashMap<Uuid, Option<Arc<LinkSession>>>>,
    tokens: Mutex<HashMap<Uuid, CachedToken>>,
    /// One refresh at a time (Google may rotate the refresh token).
    refreshing: tokio::sync::Mutex<()>,
    /// One lock per account, shared by unlink, refresh and link completion so a refresh in
    /// flight can never write a token or a row back after the account was unlinked.
    account_locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    link_sweep_interval: Mutex<Duration>,
    /// A link began to wait: the sweeper has something to do.
    link_added: tokio::sync::Notify,
    sweep_task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct AccountService {
    inner: Arc<Inner>,
}

impl AccountService {
    pub fn new(deps: AccountServiceDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                deps,
                links: Mutex::new(HashMap::new()),
                tokens: Mutex::new(HashMap::new()),
                refreshing: tokio::sync::Mutex::new(()),
                account_locks: Mutex::new(HashMap::new()),
                link_sweep_interval: Mutex::new(LINK_SWEEP_INTERVAL),
                link_added: tokio::sync::Notify::new(),
                sweep_task: Mutex::new(None),
            }),
        }
    }

    /// Change how often expired links are swept (tests). Must be called before sharing.
    pub fn with_link_sweep_interval(self, interval: Duration) -> Self {
        let inner = match Arc::try_unwrap(self.inner) {
            Ok(inner) => inner,
            Err(shared) => {
                *shared
                    .link_sweep_interval
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = interval;
                return Self { inner: shared };
            }
        };
        *inner
            .link_sweep_interval
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = interval;
        Self {
            inner: Arc::new(inner),
        }
    }

    fn account_lock(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        self.inner
            .account_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn no_links(&self) -> bool {
        self.inner
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn prune_expired_links(&self) -> usize {
        let now = self.now();
        let mut links = self.inner.links.lock().unwrap_or_else(|e| e.into_inner());
        let before = links.len();
        links.retain(|_, s| match s {
            // A placeholder is a bind in progress: keep it until it finishes or fails.
            None => true,
            Some(s) => s.expires_at > now,
        });
        before - links.len()
    }

    fn now(&self) -> Timestamp {
        (self.inner.deps.clock)()
    }

    pub fn configured(&self) -> bool {
        self.inner.deps.oauth.configured()
    }

    pub fn read_only(&self) -> bool {
        truthy(&(self.inner.deps.settings)(READ_ONLY_KEY))
    }

    fn cached_expiry(&self, id: Uuid) -> Option<Timestamp> {
        self.inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|t| t.expires_at)
    }

    fn info(&self, record: &AccountRecord) -> AccountInfo {
        record.info(self.cached_expiry(record.id))
    }

    fn cache(&self, id: Uuid, tokens: &TokenSet) -> Timestamp {
        let expires_at =
            Timestamp::from_unix(self.now().timestamp_seconds() + tokens.expires_in.max(0) as f64);
        self.inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                CachedToken {
                    token: tokens.access_token.clone(),
                    expires_at,
                },
            );
        expires_at
    }

    fn forget_token(&self, id: Uuid) {
        self.inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    // ------------------------------------------------------------------ IPC operations

    pub async fn list(&self) -> LaiResult<Vec<AccountInfo>> {
        Ok(self
            .inner
            .deps
            .store
            .list()
            .await?
            .iter()
            .map(|r| self.info(r))
            .collect())
    }

    /// Start a link: bind the loopback listener and build the consent URL.
    pub async fn begin_link(
        &self,
        provider: AccountProvider,
    ) -> LaiResult<AccountsLinkStartedPayload> {
        if !self.configured() {
            return Err(LaiError::config(
                "no Google OAuth client is configured; set [accounts] google_client_id in config.toml",
            )
            .detail("reason", REASON_NOT_CONFIGURED));
        }
        let now = self.now();
        let link_id = Uuid::new_v4();
        {
            let mut links = self.inner.links.lock().unwrap_or_else(|e| e.into_inner());
            links.retain(|_, s| match s {
                None => true,
                Some(s) => s.expires_at > now,
            });
            if links.len() >= MAX_PENDING_LINKS {
                return Err(LaiError::conflict(
                    "too many account links are waiting; finish or let one expire first",
                ));
            }
            // Reserve the slot before awaiting the bind so concurrent calls cannot exceed the cap.
            links.insert(link_id, None);
            self.inner.link_added.notify_one();
        }
        let callback = match self.inner.deps.loopback.bind().await {
            Ok(callback) => callback,
            Err(err) => {
                self.end_link(link_id);
                return Err(err);
            }
        };
        let redirect_uri = format!("http://127.0.0.1:{}/oauth2callback", callback.port());
        let verifier = pkce_verifier();
        let state = random_token(24);
        let scopes = google_scopes(self.read_only());
        let authorization_url = match self.inner.deps.oauth.authorization_url(
            &pkce_challenge(&verifier),
            &state,
            &redirect_uri,
            &scopes,
        ) {
            Ok(url) if !url.is_empty() => url,
            Ok(_) => {
                self.end_link(link_id);
                return Err(LaiError::config(
                    "the Google sign-in URL could not be built (accounts.google_auth_endpoint)",
                ));
            }
            Err(err) => {
                self.end_link(link_id);
                return Err(err);
            }
        };
        let expires_at = Timestamp::from_unix(now.timestamp_seconds() + LINK_TIMEOUT_SECONDS);
        {
            let mut links = self.inner.links.lock().unwrap_or_else(|e| e.into_inner());
            if !links.contains_key(&link_id) {
                // Stopped while the socket was binding.
                return Err(LaiError::lifecycle(
                    "the accounts service stopped while starting a link",
                ));
            }
            links.insert(
                link_id,
                Some(Arc::new(LinkSession {
                    provider,
                    verifier: Secret::new(verifier),
                    state: Secret::new(state),
                    redirect_uri: redirect_uri.clone(),
                    scopes: scopes.clone(),
                    callback,
                    expires_at,
                })),
            );
        }
        self.audit(
            "account.link_started",
            AuditOutcome::Success,
            json_map! {"link_id" => link_id.to_string(), "provider" => provider.as_str(), "scopes" => scopes.len() as i64},
        )
        .await;
        Ok(AccountsLinkStartedPayload {
            link_id,
            provider,
            authorization_url,
            redirect_uri,
            scopes,
            expires_at,
        })
    }

    /// Wait (up to `timeout_seconds`) for the browser's redirect, then exchange the code. A
    /// timeout leaves the link waiting so the app can call again; any other end removes it.
    pub async fn complete_link(
        &self,
        link_id: Uuid,
        timeout_seconds: f64,
    ) -> LaiResult<AccountInfo> {
        let session = self
            .inner
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&link_id)
            .cloned()
            .flatten()
            .ok_or_else(|| LaiError::not_found("no such account link (it may have expired)"))?;
        let now = self.now();
        let remaining = session.expires_at.timestamp_seconds() - now.timestamp_seconds();
        if remaining <= 0.0 {
            self.end_link(link_id);
            return Err(LaiError::timeout("the account link expired; start again"));
        }
        let wait = remaining.min(timeout_seconds.max(0.0));
        let result = session.callback.wait(wait, session.state.expose()).await;
        let result = match result {
            Err(err) if err.is(lai_contracts::errors::ErrorKind::RequestTimeout) => {
                return Err(LaiError::timeout("the browser has not come back yet")
                    .detail("link_id", link_id.to_string()));
            }
            other => {
                self.end_link(link_id);
                other?
            }
        };
        let outcome = self.finish_link(&session, result).await;
        match &outcome {
            Ok(info) => {
                self.audit(
                    "account.link",
                    AuditOutcome::Success,
                    json_map! {"account_id" => info.id.to_string(), "provider" => info.provider.as_str(), "can_write" => info.can_write},
                )
                .await
            }
            Err(err) => {
                self.audit(
                    "account.link",
                    AuditOutcome::Failure,
                    json_map! {"link_id" => link_id.to_string(), "error" => err.code.as_str()},
                )
                .await
            }
        }
        outcome
    }

    fn end_link(&self, link_id: Uuid) {
        self.inner
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&link_id);
    }

    async fn finish_link(
        &self,
        session: &LinkSession,
        result: LoopbackResult,
    ) -> LaiResult<AccountInfo> {
        let code = match result {
            LoopbackResult::Denied { state, .. } => {
                let reason = match state {
                    Some(s) if equal_constant_time(&s, session.state.expose()) => {
                        REASON_CONSENT_DENIED
                    }
                    _ => REASON_STATE_MISMATCH,
                };
                return Err(LaiError::permission_denied("Google did not grant access")
                    .detail("reason", reason));
            }
            LoopbackResult::Code { code, state } => {
                if !equal_constant_time(&state, session.state.expose()) {
                    return Err(LaiError::security_policy(
                        "the browser's answer does not belong to this link",
                    )
                    .detail("reason", REASON_STATE_MISMATCH));
                }
                code
            }
        };
        let tokens = self
            .inner
            .deps
            .oauth
            .exchange_code(&code, session.verifier.expose(), &session.redirect_uri)
            .await?;
        let Some(refresh_token) = tokens.refresh_token.clone() else {
            return Err(LaiError::internal(
                "Google did not send a refresh token; remove the app's access in your Google account and link again",
            ));
        };
        let (email, display_name) = self
            .inner
            .deps
            .oauth
            .user_info(&tokens.access_token)
            .await?;
        let granted: Vec<String> = if tokens.scope.trim().is_empty() {
            session.scopes.clone()
        } else {
            tokens
                .scope
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };
        let existing = self
            .inner
            .deps
            .store
            .find_by_email(session.provider, &email)
            .await?;
        let id = existing.as_ref().map_or_else(Uuid::new_v4, |r| r.id);
        // Serialized with unlink/refresh of the same account.
        let lock = self.account_lock(id);
        let _account_guard = lock.lock().await;
        // The row seen before the lock may have been unlinked while we waited.
        let existing = match existing {
            Some(old) if self.inner.deps.store.get(id).await?.is_some() => Some(old),
            _ => None,
        };
        let record = {
            let service = keychain_service(id);
            let now = self.now();
            AccountRecord {
                id,
                provider: session.provider,
                email,
                display_name,
                scopes: granted,
                keychain_service: service.clone(),
                status: AccountStatus::Linked,
                linked_at: existing.as_ref().map_or(now, |r| r.linked_at),
                last_refreshed_at: Some(now),
                last_error: None,
            }
        };
        let service = record.keychain_service.clone();
        // Keychain first: a row never points at a missing token.
        self.inner
            .deps
            .secrets
            .put(&service, REFRESH_TOKEN_ITEM, &refresh_token)
            .await?;
        if let Err(err) = self.inner.deps.store.upsert(&record).await {
            if existing.is_none() {
                let _ = self.inner.deps.secrets.delete_service(&service).await;
            }
            return Err(err);
        }
        self.cache(id, &tokens);
        Ok(self.info(&record))
    }

    pub async fn unlink(&self, account_id: Uuid) -> LaiResult<AccountsUnlinkedPayload> {
        // Waits for an in-flight refresh of this account to finish (and blocks new ones), so a
        // rotated token or a state update can never land after the delete.
        let lock = self.account_lock(account_id);
        let account_guard = lock.lock().await;
        let record = self.record(account_id).await?;
        let secrets = &self.inner.deps.secrets;
        // Revoke the refresh token (this also ends its access tokens) at Google, best effort.
        let revoked = match secrets
            .get(&record.keychain_service, REFRESH_TOKEN_ITEM)
            .await
        {
            Ok(Some(token)) => self.inner.deps.oauth.revoke(&token).await.is_ok(),
            _ => false,
        };
        self.forget_token(account_id);
        let keychain_items_deleted = match secrets.delete_service(&record.keychain_service).await {
            Ok(n) => n,
            Err(err) => {
                let mut kept = record.clone();
                kept.last_error = Some("could not delete the Keychain item; try again".into());
                let _ = self.inner.deps.store.update(&kept).await;
                self.audit(
                    "account.unlink",
                    AuditOutcome::Failure,
                    json_map! {"account_id" => account_id.to_string(), "error" => err.code.as_str()},
                )
                .await;
                return Err(err);
            }
        };
        let removed = self.inner.deps.store.delete(account_id).await?;
        let grants_revoked = match &self.inner.deps.grants {
            Some(grants) => grants
                .revoke_for_resource(&account_resource(&record.email), ACTOR)
                .await
                .unwrap_or_else(|err| {
                    warn!(target: LOG_TARGET, "could not revoke account grants: {}", err.message);
                    0
                }),
            None => 0,
        };
        self.audit(
            "account.unlink",
            AuditOutcome::Success,
            json_map! {
                "account_id" => account_id.to_string(),
                "revoked" => revoked,
                "keychain_items_deleted" => keychain_items_deleted,
                "grants_revoked" => grants_revoked,
            },
        )
        .await;
        drop(account_guard);
        drop(lock);
        let mut locks = self
            .inner
            .account_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if locks
            .get(&account_id)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            locks.remove(&account_id);
        }
        drop(locks);
        Ok(AccountsUnlinkedPayload {
            account_id,
            removed,
            revoked,
            keychain_items_deleted,
            grants_revoked,
        })
    }

    /// Get a new access token now.
    pub async fn refresh(&self, account_id: Uuid) -> LaiResult<AccountInfo> {
        let record = self.record(account_id).await?;
        let record = self.refresh_record(record, true).await?;
        Ok(self.info(&record))
    }

    // ------------------------------------------------------------------ tokens

    async fn record(&self, account_id: Uuid) -> LaiResult<AccountRecord> {
        self.inner.deps.store.get(account_id).await?.ok_or_else(|| {
            LaiError::not_found("no such linked account")
                .detail("account_id", account_id.to_string())
        })
    }

    /// Change an existing row only (never inserts): an account unlinked meanwhile stays gone.
    async fn mark(
        &self,
        mut record: AccountRecord,
        status: AccountStatus,
        error: Option<String>,
    ) -> AccountRecord {
        record.status = status;
        record.last_error = error;
        match self.inner.deps.store.update(&record).await {
            Ok(true) => {}
            Ok(false) => {
                warn!(target: LOG_TARGET, "account row disappeared before the state update");
            }
            Err(err) => {
                warn!(target: LOG_TARGET, "could not save the account state: {}", err.message);
            }
        }
        record
    }

    /// `force = false` (a tool call needing a token) reuses a token another caller refreshed
    /// while this one waited for the lock; `force = true` (`accounts.refresh`) always asks Google.
    async fn refresh_record(&self, record: AccountRecord, force: bool) -> LaiResult<AccountRecord> {
        let _one = self.inner.refreshing.lock().await;
        let lock = self.account_lock(record.id);
        let _account_guard = lock.lock().await;
        // Under the lock the row is authoritative: it may have been unlinked while we waited.
        let mut record = match self.inner.deps.store.get(record.id).await? {
            Some(current) => current,
            None => {
                self.forget_token(record.id);
                return Err(LaiError::not_found("no such linked account")
                    .detail("account_id", record.id.to_string()));
            }
        };
        if !force {
            let now = self.now().timestamp_seconds();
            let fresh = self
                .inner
                .tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&record.id)
                .is_some_and(|t| t.expires_at.timestamp_seconds() - now > REFRESH_MARGIN_SECONDS);
            if fresh {
                return Ok(record);
            }
        }
        let refresh_token = self
            .inner
            .deps
            .secrets
            .get(&record.keychain_service, REFRESH_TOKEN_ITEM)
            .await?;
        let Some(refresh_token) = refresh_token else {
            self.forget_token(record.id);
            self.mark(
                record,
                AccountStatus::NeedsRelink,
                Some("no token in the Keychain".into()),
            )
            .await;
            return Err(LaiError::permission_denied("link the account again")
                .detail("reason", REASON_NEEDS_RELINK));
        };
        match self.inner.deps.oauth.refresh(&refresh_token).await {
            Ok(tokens) => {
                // Never write a token or a row back for an account that is gone.
                if self.inner.deps.store.get(record.id).await?.is_none() {
                    self.forget_token(record.id);
                    return Err(LaiError::not_found("no such linked account")
                        .detail("account_id", record.id.to_string()));
                }
                if let Some(rotated) = &tokens.refresh_token {
                    self.inner
                        .deps
                        .secrets
                        .put(&record.keychain_service, REFRESH_TOKEN_ITEM, rotated)
                        .await?;
                }
                self.cache(record.id, &tokens);
                record.last_refreshed_at = Some(self.now());
                let record = self.mark(record, AccountStatus::Linked, None).await;
                self.audit(
                    "account.refresh",
                    AuditOutcome::Success,
                    json_map! {"account_id" => record.id.to_string()},
                )
                .await;
                Ok(record)
            }
            Err(err) if has_reason(&err, REASON_INVALID_GRANT) => {
                self.forget_token(record.id);
                let id = record.id;
                self.mark(
                    record,
                    AccountStatus::NeedsRelink,
                    Some("Google no longer accepts this link".into()),
                )
                .await;
                self.audit(
                    "account.refresh",
                    AuditOutcome::Failure,
                    json_map! {"account_id" => id.to_string(), "error" => REASON_NEEDS_RELINK},
                )
                .await;
                Err(LaiError::permission_denied(
                    "Google no longer accepts this account's link; link it again",
                )
                .detail("reason", REASON_NEEDS_RELINK))
            }
            Err(err) => {
                let id = record.id;
                self.mark(
                    record,
                    AccountStatus::Linked,
                    Some(err.message.chars().take(200).collect()),
                )
                .await;
                self.audit(
                    "account.refresh",
                    AuditOutcome::Failure,
                    json_map! {"account_id" => id.to_string(), "error" => err.code.as_str()},
                )
                .await;
                Err(err)
            }
        }
    }

    /// A valid access token (refreshed when it expires within a minute).
    async fn access_token(&self, record: &AccountRecord) -> LaiResult<Secret> {
        let now = self.now().timestamp_seconds();
        if let Some(cached) = self
            .inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&record.id)
            .filter(|t| t.expires_at.timestamp_seconds() - now > REFRESH_MARGIN_SECONDS)
        {
            return Ok(cached.token.clone());
        }
        self.refresh_record(record.clone(), false).await?;
        self.inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&record.id)
            .map(|t| t.token.clone())
            .ok_or_else(|| LaiError::internal("no access token after refresh"))
    }

    /// Run `call` with an access token; on 401 refresh once and try again.
    async fn with_token<T, F, Fut>(&self, record: &AccountRecord, call: F) -> LaiResult<T>
    where
        F: Fn(Secret) -> Fut,
        Fut: std::future::Future<Output = LaiResult<T>>,
    {
        let token = self.access_token(record).await?;
        match call(token).await {
            Err(err) if has_reason(&err, REASON_UNAUTHORIZED) => {
                self.forget_token(record.id);
                let token = self.access_token(record).await?;
                call(token).await
            }
            other => other,
        }
    }

    // ------------------------------------------------------------------ tool operations

    /// The account a tool names (`account`: email or id), or the only linked account.
    pub async fn resolve(&self, account: Option<&str>) -> LaiResult<AccountRecord> {
        let all = self.inner.deps.store.list().await?;
        let found = match account.map(str::trim).filter(|a| !a.is_empty()) {
            Some(name) => all
                .into_iter()
                .find(|r| r.email.eq_ignore_ascii_case(name) || r.id.to_string() == name),
            None if all.len() == 1 => all.into_iter().next(),
            None if all.is_empty() => {
                return Err(LaiError::not_found(
                    "no Google account is linked; link one in Settings > Accounts",
                ))
            }
            None => {
                return Err(LaiError::validation(
                    "several accounts are linked; say which one (its email)",
                ))
            }
        };
        let record =
            found.ok_or_else(|| LaiError::not_found("no linked account with that email"))?;
        if record.status == AccountStatus::NeedsRelink {
            return Err(LaiError::permission_denied(format!(
                "{} must be linked again in Settings > Accounts",
                record.email
            ))
            .detail("reason", REASON_NEEDS_RELINK));
        }
        Ok(record)
    }

    /// A write needs `accounts.read_only` off and the scope of that particular action only
    /// (`SCOPE_GMAIL_SEND` for mail, `SCOPE_CALENDAR_WRITE` for events), so a partial consent
    /// (e.g. mail only) still allows the action it covers.
    pub fn ensure_writable_for(&self, record: &AccountRecord, scope: &str) -> LaiResult<()> {
        if self.read_only() {
            return Err(LaiError::permission_denied(
                "linked accounts are read-only (Settings > Accounts > Read only)",
            )
            .detail("reason", REASON_READ_ONLY));
        }
        if !record.has_scope(scope) {
            let action = match scope {
                SCOPE_GMAIL_SEND => "sending mail",
                SCOPE_CALENDAR_WRITE => "changing the calendar",
                _ => "writing",
            };
            return Err(LaiError::permission_denied(format!(
                "{} was not linked with the scope for {action}; link it again to allow it",
                record.email
            ))
            .detail("reason", REASON_SCOPE_MISSING)
            .detail("scope", scope));
        }
        Ok(())
    }

    /// Whether both write scopes were granted (the account information's `can_write`).
    pub fn ensure_writable(&self, record: &AccountRecord) -> LaiResult<()> {
        if self.read_only() {
            return Err(LaiError::permission_denied(
                "linked accounts are read-only (Settings > Accounts > Read only)",
            )
            .detail("reason", REASON_READ_ONLY));
        }
        if !record.can_write() {
            return Err(LaiError::permission_denied(format!(
                "{} was linked for reading only; link it again to allow sending",
                record.email
            ))
            .detail("reason", REASON_SCOPE_MISSING));
        }
        Ok(())
    }

    pub async fn gmail_search(
        &self,
        record: &AccountRecord,
        query: &str,
        limit: i64,
    ) -> LaiResult<Vec<MailMessageSummary>> {
        let google = self.inner.deps.google.clone();
        self.with_token(record, |t| {
            let google = google.clone();
            let query = query.to_string();
            async move { google.gmail_search(&t, &query, limit).await }
        })
        .await
    }

    pub async fn gmail_read(
        &self,
        record: &AccountRecord,
        message_id: &str,
    ) -> LaiResult<MailMessage> {
        let google = self.inner.deps.google.clone();
        self.with_token(record, |t| {
            let google = google.clone();
            let id = message_id.to_string();
            async move { google.gmail_read(&t, &id).await }
        })
        .await
    }

    pub async fn calendar_events(
        &self,
        record: &AccountRecord,
        time_min: &str,
        time_max: &str,
        limit: i64,
    ) -> LaiResult<Vec<CalendarEvent>> {
        let google = self.inner.deps.google.clone();
        self.with_token(record, |t| {
            let google = google.clone();
            let (a, b) = (time_min.to_string(), time_max.to_string());
            async move { google.calendar_events(&t, &a, &b, limit).await }
        })
        .await
    }

    /// Send mail. The caller has the user's confirmed approval for exactly this mail.
    pub async fn gmail_send(
        &self,
        record: &AccountRecord,
        mail: &OutgoingMail,
    ) -> LaiResult<String> {
        self.ensure_writable_for(record, SCOPE_GMAIL_SEND)?;
        let google = self.inner.deps.google.clone();
        let from = record.email.clone();
        let result = self
            .with_token(record, |t| {
                let google = google.clone();
                let (from, mail) = (from.clone(), mail.clone());
                async move { google.gmail_send(&t, &from, &mail).await }
            })
            .await;
        self.audit(
            "account.mail_send",
            if result.is_ok() {
                AuditOutcome::Success
            } else {
                AuditOutcome::Failure
            },
            json_map! {"account_id" => record.id.to_string(), "recipients" => mail.to.len() as i64},
        )
        .await;
        result
    }

    /// Create an event. The caller has the user's confirmed approval for exactly this event.
    pub async fn calendar_create(
        &self,
        record: &AccountRecord,
        event: &NewCalendarEvent,
    ) -> LaiResult<CalendarEvent> {
        self.ensure_writable_for(record, SCOPE_CALENDAR_WRITE)?;
        let google = self.inner.deps.google.clone();
        let result = self
            .with_token(record, |t| {
                let google = google.clone();
                let event = event.clone();
                async move { google.calendar_create(&t, &event).await }
            })
            .await;
        self.audit(
            "account.calendar_create",
            if result.is_ok() {
                AuditOutcome::Success
            } else {
                AuditOutcome::Failure
            },
            json_map! {"account_id" => record.id.to_string()},
        )
        .await;
        result
    }

    async fn audit(&self, event: &str, outcome: AuditOutcome, details: JsonMap) {
        let mut e = AuditEvent::new(event, ACTOR, outcome);
        e.details = details;
        if let Err(err) = self.inner.deps.audit.record(e).await {
            warn!(target: LOG_TARGET, "audit failed: {}", err.message);
        }
    }
}

#[async_trait]
impl Component for AccountService {
    fn name(&self) -> &str {
        "accounts"
    }

    async fn start(&self) -> LaiResult<()> {
        let interval = *self
            .inner
            .link_sweep_interval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let service = self.clone();
        let task = tokio::spawn(async move {
            let interval = interval.max(Duration::from_millis(5));
            loop {
                // Links are rare: sleep until there is one.
                while service.no_links() {
                    service.inner.link_added.notified().await;
                }
                tokio::time::sleep(interval).await;
                service.prune_expired_links();
            }
        });
        if let Some(old) = self
            .inner
            .sweep_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(task)
        {
            old.abort();
        }
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        let task = self
            .inner
            .sweep_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.inner
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.inner
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        if self.configured() {
            HealthCheck::ok()
        } else {
            HealthCheck::ok_with("no OAuth client configured")
        }
    }
}

/// Upper bound for `accounts.complete_link`'s wait when the request has no deadline.
pub const DEFAULT_COMPLETE_WAIT: Duration = Duration::from_secs(120);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_example() {
        // RFC 7636 appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = pkce_verifier();
        assert_eq!(v.len(), 64);
        assert!(v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(v, pkce_verifier());
    }

    #[test]
    fn constant_time_compare() {
        assert!(equal_constant_time("abc", "abc"));
        assert!(!equal_constant_time("abc", "abd"));
        assert!(!equal_constant_time("abc", "ab"));
    }
}
