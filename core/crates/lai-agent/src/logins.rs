//! Website sign-ins (Settings › Accounts): the user signs in to a site once, in a visible Chromium
//! window, and agent tasks may then open that site signed in, each time with approval.
//!
//! Where the secrets go:
//!
//! * the password: app → core → Keychain when saved; Keychain → sign-in window when the user presses
//!   Sign in. Nothing else reads it: there is no tool, IPC answer, audit event or log with it;
//! * the session cookies: sign-in window → Keychain; Keychain → the private browser context of a
//!   task the user approved. When that task's browser closes, the (possibly renewed) cookies of the
//!   same sites go back to the Keychain. No tool returns a cookie.

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::browser_policy::{parse_origin, site_of};
use lai_contracts::components::accounts::{Secret, SecretStore};
use lai_contracts::components::browser::BrowserWorkerHost;
use lai_contracts::components::logins::{
    password_service, session_service, SiteLogin, SiteLoginStore, LOGIN_WINDOW_TIMEOUT_SECONDS,
    MAX_LOGINS, PASSWORD_ITEM, SESSION_ITEM,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc_payloads::{
    LoginWindowPayload, LoginsAnswerPayload, LoginsListResultPayload, LoginsSavePayload,
};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::{json_map, JsonMap, JsonValue};
use uuid::Uuid;

use crate::browser::{HostFactory, LoginSink, OP_TIMEOUT};

const LOG_TARGET: &str = "lai_core.application.logins";

struct Window {
    login_id: Uuid,
    host: Arc<dyn BrowserWorkerHost>,
    opened_at: Timestamp,
}

pub struct LoginServiceDeps {
    pub store: Arc<dyn SiteLoginStore>,
    pub secrets: Arc<dyn SecretStore>,
    /// Starts the sign-in window's own Chromium; `None` when no Chromium with windows was found.
    pub window_factory: Option<HostFactory>,
    pub audit: Arc<dyn AuditSink>,
}

struct Inner {
    deps: LoginServiceDeps,
    window: tokio::sync::Mutex<Option<Window>>,
    /// One change to the rows and their Keychain items at a time.
    changes: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct LoginService {
    inner: Arc<Inner>,
}

/// A sign-in page: https, or http on this Mac's loopback (local development).
fn sign_in_origin(url: &str) -> LaiResult<String> {
    let origin =
        parse_origin(url).map_err(|_| LaiError::validation("the sign-in address is not valid"))?;
    let loopback = matches!(
        origin.host.as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "::1"
    );
    let origin = origin.to_string();
    if origin.starts_with("https://") || (loopback && origin.starts_with("http://")) {
        Ok(origin)
    } else {
        Err(LaiError::validation(
            "the sign-in address must start with https://",
        ))
    }
}

fn flag(map: &JsonMap, key: &str) -> bool {
    map.get(key).and_then(JsonValue::as_bool).unwrap_or(false)
}

fn cookie_host(cookie: &JsonValue) -> Option<&str> {
    cookie
        .get("domain")
        .and_then(JsonValue::as_str)
        .map(|d| d.trim_start_matches('.'))
}

/// Whether a cookie is of the sign-in page's own site. A fresh Chromium window holds cookies of
/// its own for google.com, which say nothing about a sign-in elsewhere.
fn of_site(cookie: &JsonValue, origin: &str) -> bool {
    let Ok(origin) = parse_origin(origin) else {
        return false;
    };
    cookie_host(cookie).is_some_and(|h| site_of(h) == site_of(&origin.host))
}

/// The cookies of `fresh` that belong to the sites `saved` came from.
fn same_sites(saved: &[JsonValue], fresh: Vec<JsonValue>) -> Vec<JsonValue> {
    let under = |a: &str, b: &str| a == b || a.ends_with(&format!(".{b}"));
    fresh
        .into_iter()
        .filter(|c| {
            cookie_host(c).is_some_and(|h| {
                saved
                    .iter()
                    .filter_map(cookie_host)
                    .any(|s| under(h, s) || under(s, h))
            })
        })
        .collect()
}

impl LoginService {
    pub fn new(deps: LoginServiceDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                deps,
                window: tokio::sync::Mutex::new(None),
                changes: tokio::sync::Mutex::new(()),
            }),
        }
    }

    async fn audit(&self, event: &str, outcome: AuditOutcome, login: &SiteLogin) {
        // The site and the row only: no user name, no secret.
        let details = json_map! {
            "login_id" => login.id.to_string(),
            "origin" => login.origin.clone(),
        };
        let _ = self
            .inner
            .deps
            .audit
            .record(AuditEvent::new(event, "logins", outcome).with_details(details))
            .await;
    }

    async fn require(&self, id: Uuid) -> LaiResult<SiteLogin> {
        self.inner
            .deps
            .store
            .get(id)
            .await?
            .ok_or_else(|| LaiError::not_found("no such website sign-in"))
    }

    // ------------------------------------------------------------------ IPC operations

    /// The saved sign-ins and the open sign-in window, if any. A window the user closed (or that
    /// has been open too long) is finished here.
    pub async fn list(&self) -> LaiResult<LoginsListResultPayload> {
        let mut window = self.inner.window.lock().await;
        let mut open = None;
        let mut note = None;
        if let Some(active) = window.as_ref() {
            let text = |map: &JsonMap, key: &str| {
                map.get(key)
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let status = active.host.call("status", OP_TIMEOUT, JsonMap::new()).await;
            let age = utc_now().timestamp_seconds() - active.opened_at.timestamp_seconds();
            match status {
                // An automatic sign-in got through: keep its session and close the window.
                Ok(status) if text(&status, "step").as_deref() == Some("done") => {
                    if let Err(err) = self.keep_session(active).await {
                        note = Some(err.message.clone());
                    }
                    self.close(window.take()).await;
                }
                Ok(status) if flag(&status, "open") && age < LOGIN_WINDOW_TIMEOUT_SECONDS => {
                    open = Some(LoginWindowPayload {
                        login_id: active.login_id,
                        page_origin: status
                            .get("origin")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string),
                        sign_in_form: flag(&status, "sign_in_form"),
                        filled_username: flag(&status, "filled_username"),
                        filled_password: flag(&status, "filled_password"),
                        step: text(&status, "step"),
                        number: text(&status, "number"),
                        message: text(&status, "message"),
                        choices: status
                            .get("choices")
                            .and_then(JsonValue::as_array)
                            .map(|c| {
                                c.iter()
                                    .filter_map(JsonValue::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        code_refused: flag(&status, "code_refused"),
                        hidden: flag(&status, "hidden"),
                    });
                }
                Ok(status) => {
                    // Closed by the user: keep the session when the sign-in had got through.
                    if flag(&status, "open") {
                        note = Some("the sign-in window was open too long and was closed".into());
                    } else if let Err(err) = self.keep_session(active).await {
                        note = Some(err.message.clone());
                    }
                    self.close(window.take()).await;
                }
                Err(_) => {
                    note = Some("the sign-in window was closed before the sign-in finished".into());
                    self.close(window.take()).await;
                }
            }
        }
        drop(window);
        Ok(LoginsListResultPayload {
            available: self.inner.deps.window_factory.is_some(),
            logins: self.inner.deps.store.list().await?,
            window: open,
            note,
        })
    }

    /// Add a sign-in, or change one (`password` null keeps the saved password).
    pub async fn save(&self, p: LoginsSavePayload) -> LaiResult<()> {
        // A sign-in still running was started for the address and the user before this change.
        if let Some(id) = p.id {
            self.close_window_of(id).await;
        }
        let _changes = self.inner.changes.lock().await;
        let deps = &self.inner.deps;
        let name = p.name.trim().to_string();
        let login_url = p.login_url.trim().to_string();
        let username = p.username.trim().to_string();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(LaiError::validation("give the sign-in a name"));
        }
        let origin = sign_in_origin(&login_url)?;
        let all = deps.store.list().await?;
        if all
            .iter()
            .any(|l| Some(l.id) != p.id && l.name.to_lowercase() == name.to_lowercase())
        {
            return Err(LaiError::conflict(
                "a sign-in with this name already exists",
            ));
        }
        let password = p.password.filter(|s| !s.is_empty()).map(Secret::new);
        let mut login = match p.id {
            Some(id) => self.require(id).await?,
            None if all.len() >= MAX_LOGINS => {
                return Err(LaiError::conflict("too many saved sign-ins"));
            }
            None => SiteLogin {
                id: Uuid::new_v4(),
                name: String::new(),
                login_url: String::new(),
                origin: origin.clone(),
                username: username.clone(),
                has_password: false,
                agent_access: false,
                signed_in_at: None,
                last_used_at: None,
                created_at: utc_now(),
            },
        };
        // A saved password belongs to the site and user it was typed for: it never follows an edit
        // to another address or user name.
        if login.origin != origin || login.username != username {
            deps.secrets
                .delete_service(&password_service(login.id))
                .await?;
            deps.secrets
                .delete_service(&session_service(login.id))
                .await?;
            login.has_password = false;
            login.signed_in_at = None;
        }
        if let Some(password) = &password {
            deps.secrets
                .put(&password_service(login.id), PASSWORD_ITEM, password)
                .await?;
            login.has_password = true;
        }
        login.name = name;
        login.login_url = login_url;
        login.origin = origin;
        login.username = username;
        login.agent_access = p.agent_access;
        let stored = if p.id.is_some() {
            deps.store.update(&login).await.map(|_| ())
        } else {
            deps.store.insert(&login).await
        };
        if stored.is_err() && p.id.is_none() {
            // Do not leave a password behind that no row names.
            let _ = deps
                .secrets
                .delete_service(&password_service(login.id))
                .await;
        }
        stored?;
        self.audit("login.save", AuditOutcome::Success, &login)
            .await;
        Ok(())
    }

    /// Remove a sign-in with its password and its session.
    pub async fn delete(&self, id: Uuid) -> LaiResult<()> {
        self.close_window_of(id).await;
        let _changes = self.inner.changes.lock().await;
        let login = self.require(id).await?;
        let deps = &self.inner.deps;
        deps.secrets.delete_service(&password_service(id)).await?;
        deps.secrets.delete_service(&session_service(id)).await?;
        deps.store.delete(id).await?;
        self.audit("login.delete", AuditOutcome::Success, &login)
            .await;
        Ok(())
    }

    /// Forget the session (the saved password stays).
    pub async fn sign_out(&self, id: Uuid) -> LaiResult<()> {
        let _changes = self.inner.changes.lock().await;
        let mut login = self.require(id).await?;
        self.inner
            .deps
            .secrets
            .delete_service(&session_service(id))
            .await?;
        login.signed_in_at = None;
        self.inner.deps.store.update(&login).await?;
        self.audit("login.sign_out", AuditOutcome::Success, &login)
            .await;
        Ok(())
    }

    /// Open the sign-in window and fill in the saved user name and password. With both saved the
    /// window stays minimized and signs in by itself; the user is asked only for what the site
    /// wants besides them. This is the only place a password is read back from the Keychain.
    pub async fn sign_in(&self, id: Uuid) -> LaiResult<()> {
        let login = self.require(id).await?;
        let Some(factory) = &self.inner.deps.window_factory else {
            return Err(LaiError::browser_unavailable(
                "no Chromium that can show a window was found on this Mac",
            ));
        };
        let mut window = self.inner.window.lock().await;
        if window.as_ref().is_some_and(|w| w.host.alive()) {
            return Err(LaiError::conflict("a sign-in window is already open"));
        }
        self.close(window.take()).await;
        let password = if login.has_password {
            self.inner
                .deps
                .secrets
                .get(&password_service(id), PASSWORD_ITEM)
                .await?
        } else {
            None
        };
        let host = factory();
        host.start().await?;
        let begun = host
            .call(
                "begin",
                OP_TIMEOUT,
                json_map! {
                    "url" => login.login_url.clone(),
                    "username" => login.username.clone(),
                    "password" => password.as_ref().map(|p| p.expose().to_string()),
                    "automatic" => password.is_some() && !login.username.is_empty(),
                },
            )
            .await;
        if let Err(err) = begun {
            host.shutdown(5.0).await;
            return Err(err);
        }
        *window = Some(Window {
            login_id: id,
            host,
            opened_at: utc_now(),
        });
        self.audit("login.window_open", AuditOutcome::Success, &login)
            .await;
        Ok(())
    }

    /// The user's code or choice for the page an automatic sign-in waits at. The code goes to the
    /// window only: it is not stored, audited or logged.
    pub async fn answer(&self, p: LoginsAnswerPayload) -> LaiResult<()> {
        let window = self.inner.window.lock().await;
        let Some(active) = window.as_ref() else {
            return Err(LaiError::not_found("no sign-in window is open"));
        };
        let (op, args) = match (p.code, p.choice, p.show_window) {
            (Some(code), None, false) => {
                let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
                if code.is_empty() || code.len() > 64 || code.chars().any(char::is_control) {
                    return Err(LaiError::validation("type the verification code"));
                }
                ("answer", json_map! {"code" => code})
            }
            (None, Some(choice), false) => ("answer", json_map! {"choice" => choice}),
            (None, None, true) => ("show", JsonMap::new()),
            _ => return Err(LaiError::validation("give one answer")),
        };
        active.host.call(op, OP_TIMEOUT, args).await.map(|_| ())
    }

    /// The user is done in the window: keep the session (or, with `cancel`, nothing).
    pub async fn finish(&self, cancel: bool) -> LaiResult<()> {
        let mut window = self.inner.window.lock().await;
        let Some(active) = window.as_ref() else {
            return Err(LaiError::not_found("no sign-in window is open"));
        };
        if !cancel {
            self.keep_session(active).await?; // on failure the window stays open
        }
        self.close(window.take()).await;
        Ok(())
    }

    async fn keep_session(&self, window: &Window) -> LaiResult<()> {
        let result = window
            .host
            .call("finish", OP_TIMEOUT, JsonMap::new())
            .await?;
        let _changes = self.inner.changes.lock().await;
        let mut login = self.require(window.login_id).await?;
        let cookies = match result.get("cookies") {
            Some(JsonValue::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        let on_form = flag(&result, "sign_in_form")
            && result.get("origin").and_then(JsonValue::as_str) == Some(login.origin.as_str());
        if on_form || !cookies.iter().any(|c| of_site(c, &login.origin)) {
            return Err(LaiError::conflict(
                "the window still shows the sign-in form; finish signing in first",
            )
            .detail("reason", "not_signed_in"));
        }
        self.put_session(login.id, &cookies).await?;
        login.signed_in_at = Some(utc_now());
        self.inner.deps.store.update(&login).await?;
        self.audit("login.sign_in", AuditOutcome::Success, &login)
            .await;
        Ok(())
    }

    async fn put_session(&self, id: Uuid, cookies: &[JsonValue]) -> LaiResult<()> {
        let text = serde_json::to_string(cookies)
            .map_err(|_| LaiError::internal("could not store the session"))?;
        self.inner
            .deps
            .secrets
            .put(&session_service(id), SESSION_ITEM, &Secret::new(text))
            .await
    }

    async fn session(&self, id: Uuid) -> LaiResult<Vec<JsonValue>> {
        let secret = self
            .inner
            .deps
            .secrets
            .get(&session_service(id), SESSION_ITEM)
            .await?;
        Ok(secret
            .and_then(|s| serde_json::from_str(s.expose()).ok())
            .unwrap_or_default())
    }

    async fn close(&self, window: Option<Window>) {
        if let Some(window) = window {
            window.host.shutdown(10.0).await;
        }
    }

    async fn close_window_of(&self, id: Uuid) {
        let mut window = self.inner.window.lock().await;
        if window.as_ref().is_some_and(|w| w.login_id == id) {
            self.close(window.take()).await;
        }
    }

    // ------------------------------------------------------------------ agent tasks

    /// The sign-in a task means by `name`, if it may ask for it now. The errors name only sites
    /// that are open to agent tasks.
    pub async fn resolve_for_agent(&self, name: &str) -> LaiResult<SiteLogin> {
        let wanted = name.trim().to_lowercase();
        let usable: Vec<SiteLogin> = self
            .inner
            .deps
            .store
            .list()
            .await?
            .into_iter()
            .filter(|l| l.agent_access)
            .collect();
        let found = usable.iter().find(|l| {
            l.name.to_lowercase() == wanted
                || l.origin == wanted
                || l.origin.split("://").nth(1) == Some(wanted.as_str())
        });
        match found {
            Some(login) if login.signed_in_at.is_some() => Ok(login.clone()),
            Some(login) => Err(LaiError::not_found(format!(
                "the user is not signed in to {}; ask them to press Sign in in Settings › Accounts",
                login.name
            ))),
            None => {
                let names: Vec<String> = usable.iter().map(|l| l.name.clone()).collect();
                Err(LaiError::not_found(if names.is_empty() {
                    "no website sign-in is open to tasks; the user can add one in Settings › Accounts"
                        .to_string()
                } else {
                    format!("no such website sign-in; available: {}", names.join(", "))
                }))
            }
        }
    }

    /// The session cookies for one approved use (goes to the task's browser context only).
    pub async fn session_for_use(&self, id: Uuid) -> LaiResult<JsonValue> {
        let _changes = self.inner.changes.lock().await;
        let mut login = self.require(id).await?;
        let cookies = self.session(id).await?;
        if !login.agent_access || login.signed_in_at.is_none() || cookies.is_empty() {
            return Err(LaiError::not_found("this sign-in cannot be used any more"));
        }
        login.last_used_at = Some(utc_now());
        self.inner.deps.store.update(&login).await?;
        self.audit("login.use", AuditOutcome::Success, &login).await;
        Ok(JsonValue::Array(cookies))
    }
}

#[async_trait]
impl LoginSink for LoginService {
    /// A task's browser closes: keep the sites' renewed cookies, unless the user signed out,
    /// signed in again or removed the sign-in meanwhile.
    async fn session_closed(&self, login_id: Uuid, applied_at: Timestamp, cookies: Vec<JsonValue>) {
        let _changes = self.inner.changes.lock().await;
        let kept = async {
            let login = self.require(login_id).await?;
            if login.signed_in_at.is_none_or(|at| at > applied_at) {
                return Ok(());
            }
            let saved = self.session(login_id).await?;
            let fresh = same_sites(&saved, cookies);
            if fresh.is_empty() {
                return Ok(());
            }
            self.put_session(login_id, &fresh).await
        }
        .await;
        if let Err(err) = kept {
            log::warn!(target: LOG_TARGET, "a renewed session was not kept: {}", err.message);
        }
    }
}

#[async_trait]
impl Component for LoginService {
    fn name(&self) -> &str {
        "logins"
    }

    async fn start(&self) -> LaiResult<()> {
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        let window = self.inner.window.lock().await.take();
        self.close(window).await;
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        HealthCheck::ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_secure_sign_in_pages() {
        assert_eq!(
            sign_in_origin("https://github.com/login").unwrap(),
            "https://github.com"
        );
        assert!(sign_in_origin("http://127.0.0.1:8080/login").is_ok());
        assert!(sign_in_origin("http://github.com/login").is_err());
        assert!(sign_in_origin("file:///etc/passwd").is_err());
    }

    #[test]
    fn renewed_cookies_stay_with_their_sites() {
        let saved = vec![
            json!({"domain": ".google.com"}),
            json!({"domain": "github.com"}),
        ];
        let fresh = vec![
            json!({"domain": "accounts.google.com", "name": "a"}),
            json!({"domain": ".github.com", "name": "b"}),
            json!({"domain": "evil.example", "name": "c"}),
            json!({"domain": "notgithub.com", "name": "d"}),
        ];
        let kept = same_sites(&saved, fresh);
        let names: Vec<&str> = kept.iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn only_the_sites_own_cookies_tell_of_a_sign_in() {
        let of =
            |domain: &str, origin: &str| of_site(&serde_json::json!({"domain": domain}), origin);
        assert!(of(".github.com", "https://github.com"));
        assert!(of(".naver.com", "https://nid.naver.com"));
        assert!(of("127.0.0.1", "http://127.0.0.1:8080"));
        assert!(!of(".google.com", "https://github.com"));
        assert!(of(".google.com", "https://accounts.google.com"));
        assert!(of(".shop.co.kr", "https://nid.shop.co.kr"));
        assert!(!of(".ads.co.kr", "https://nid.shop.co.kr"));
        // On shared hosting one user's cookies are not another user's.
        assert!(of(".alice.github.io", "https://alice.github.io"));
        assert!(!of(".evil.github.io", "https://alice.github.io"));
        assert!(of(".alice.pages.dev", "https://alice.pages.dev"));
        assert!(!of(".evil.pages.dev", "https://alice.pages.dev"));
        assert!(!of("10.0.0.1", "http://127.0.0.1:8080"));
    }
}
