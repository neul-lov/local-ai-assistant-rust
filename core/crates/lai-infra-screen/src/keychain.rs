//! Keychain access through `LAINativeHelper` (Phase 6).
//!
//! OAuth refresh tokens live only in the macOS Keychain (generic passwords, this device only,
//! not synchronised). The core reaches the Keychain through the helper's `keychain_set`,
//! `keychain_get` and `keychain_delete` operations; the helper refuses any service outside
//! [`KEYCHAIN_SERVICE_PREFIX`], and so does this host before anything is sent.
//!
//! This uses its own helper process, separate from the screen engine's, so turning screen
//! capture off still means no screen helper. It starts on first use and stops after
//! [`KEYCHAIN_IDLE`] without use. Secrets never reach a log: requests and answers are not
//! logged, and errors carry no values.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::accounts::{Secret, SecretStore, KEYCHAIN_SERVICE_PREFIX};
use lai_contracts::components::screen::ScreenHelper;
use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::{json, Value};

use crate::{HelperCommand, SubprocessScreenHelper, REQUEST_TIMEOUT};

/// How long the Keychain helper stays up after its last use.
pub const KEYCHAIN_IDLE: Duration = Duration::from_secs(30);

/// A Keychain service name this app may use: the prefix, then letters, digits, `-` or `.`.
pub fn check_service(service: &str) -> LaiResult<()> {
    let rest = service.strip_prefix(KEYCHAIN_SERVICE_PREFIX);
    match rest {
        Some(rest)
            if !rest.is_empty()
                && rest.len() <= 128
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') =>
        {
            Ok(())
        }
        _ => Err(LaiError::permission_denied(
            "this Keychain item does not belong to the assistant",
        )),
    }
}

fn check_account(account: &str) -> LaiResult<()> {
    if !account.is_empty()
        && account.len() <= 64
        && account
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Ok(())
    } else {
        Err(LaiError::validation("not a valid Keychain item name"))
    }
}

struct State {
    helper: tokio::sync::Mutex<Option<Arc<SubprocessScreenHelper>>>,
    generation: AtomicU64,
}

/// Something that finds the helper executable when one is needed (so a helper built after the
/// core started is still found, P5-L8).
pub type HelperResolver = Arc<dyn Fn() -> Option<HelperCommand> + Send + Sync>;

/// [`SecretStore`] backed by the macOS Keychain through the helper.
pub struct NativeKeychain {
    resolver: HelperResolver,
    log_path: Option<PathBuf>,
    idle: Duration,
    state: Arc<State>,
}

impl NativeKeychain {
    pub fn new(command: Option<HelperCommand>, log_path: Option<PathBuf>) -> Self {
        Self::with_idle(command, log_path, KEYCHAIN_IDLE)
    }

    pub fn with_idle(
        command: Option<HelperCommand>,
        log_path: Option<PathBuf>,
        idle: Duration,
    ) -> Self {
        Self::with_resolver_and_idle(
            Arc::new(move || command.clone()),
            log_path,
            idle,
        )
    }

    /// Look the helper up on every start (`resolver` runs each time the helper must be started).
    pub fn with_resolver(resolver: HelperResolver, log_path: Option<PathBuf>) -> Self {
        Self::with_resolver_and_idle(resolver, log_path, KEYCHAIN_IDLE)
    }

    pub fn with_resolver_and_idle(
        resolver: HelperResolver,
        log_path: Option<PathBuf>,
        idle: Duration,
    ) -> Self {
        Self {
            resolver,
            log_path,
            idle,
            state: Arc::new(State {
                helper: tokio::sync::Mutex::new(None),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// The running helper's pid, if one runs (tests and status).
    pub async fn running_pid(&self) -> Option<i64> {
        let guard = self.state.helper.lock().await;
        guard
            .as_ref()
            .filter(|h| h.is_running())
            .and_then(|h| h.pid())
    }

    /// Stop the helper now (shutdown and app exit).
    pub async fn stop(&self) {
        let helper = self.state.helper.lock().await.take();
        if let Some(helper) = helper {
            helper.stop().await;
        }
    }

    async fn helper(&self) -> LaiResult<Arc<SubprocessScreenHelper>> {
        let mut guard = self.state.helper.lock().await;
        if let Some(helper) = guard.as_ref().filter(|h| h.is_running()) {
            return Ok(helper.clone());
        }
        let Some(command) = (self.resolver)() else {
            return Err(LaiError::not_found(
                "the Keychain helper (LAINativeHelper) was not found",
            ));
        };
        let helper =
            Arc::new(SubprocessScreenHelper::start(&command, self.log_path.as_deref()).await?);
        *guard = Some(helper.clone());
        Ok(helper)
    }

    /// Stop the helper once it has been idle for `self.idle`, unless a newer call started.
    fn schedule_idle_stop(&self, generation: u64) {
        let state = self.state.clone();
        let idle = self.idle;
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            // Hold the helper lock while re-checking: a call that started meanwhile bumped the
            // generation, and no call can be using the helper between our check and the take.
            let mut guard = state.helper.lock().await;
            if state.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let helper = guard.take();
            drop(guard);
            if let Some(helper) = helper {
                helper.stop().await;
            }
        });
    }

    async fn call(&self, op: &str, args: Value) -> LaiResult<Value> {
        // Bump the generation *before* using the helper, so a timer armed by an earlier call
        // cannot stop the helper while this call is in flight.
        let generation = self.state.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let helper = self.helper().await?;
        let result = helper.call(op, args, REQUEST_TIMEOUT).await;
        self.schedule_idle_stop(generation);
        result
    }
}

#[async_trait]
impl SecretStore for NativeKeychain {
    async fn put(&self, service: &str, account: &str, secret: &Secret) -> LaiResult<()> {
        check_service(service)?;
        check_account(account)?;
        if secret.is_empty() {
            return Err(LaiError::validation("an empty secret cannot be stored"));
        }
        self.call(
            "keychain_set",
            json!({"service": service, "account": account, "secret": secret.expose()}),
        )
        .await
        .map(|_| ())
    }

    async fn get(&self, service: &str, account: &str) -> LaiResult<Option<Secret>> {
        check_service(service)?;
        check_account(account)?;
        let value = self
            .call(
                "keychain_get",
                json!({"service": service, "account": account}),
            )
            .await?;
        Ok(value
            .get("secret")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(Secret::new))
    }

    async fn delete_service(&self, service: &str) -> LaiResult<i64> {
        check_service(service)?;
        let value = self
            .call("keychain_delete", json!({"service": service}))
            .await?;
        Ok(value.get("deleted").and_then(Value::as_i64).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_services() {
        assert!(check_service(
            "com.localaiassistant.accounts.0b6c1f9e-1c55-4b8e-9d55-3d1f8a2e7c10"
        )
        .is_ok());
        assert!(check_service("com.localaiassistant.accounts.").is_err());
        assert!(check_service("com.apple.account.Google").is_err());
        assert!(check_service("com.localaiassistant.accounts.x/../y").is_err());
        assert!(check_service("com.localaiassistant.accountsX.y").is_err());
        assert!(check_account("refresh_token").is_ok());
        assert!(check_account("a b").is_err());
    }
}
