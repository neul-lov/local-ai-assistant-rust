//! Screen Engine service (Phase 5): privacy gating, the native helper's lifetime, deduplication,
//! the in-memory capture history and the screen section of prompts.
//!
//! * **Off by default, no process while off.** The helper (`LAINativeHelper`) is started only when
//!   a capture or a permission request needs it *and* `screen.capture_enabled` is on. Turning the
//!   switch off (or stopping the core) stops the helper and discards every kept capture.
//! * **Exclusion before reading.** The frontmost app is asked for first (no pixels); an app in
//!   `screen.excluded_apps` ends the attempt before `capture` is sent. The helper also filters the
//!   excluded apps' windows out of the frame, and the core checks the frontmost app of the result
//!   again (the user may have switched apps in between).
//! * **Unchanged frames are skipped.** The helper compares the 64-bit difference hash of the new
//!   frame with the previous kept one and skips OCR when they are within
//!   [`PHASH_UNCHANGED_DISTANCE`] bits; the core checks the same distance and also skips text that
//!   is identical (after whitespace normalization) to the previous capture.
//! * **Kept in memory only.** Text is never written to the database or to disk. With
//!   `screen.retention_hours = 0` a capture's text is discarded as soon as it went into a prompt
//!   (and when a newer capture arrives); otherwise after that many hours.
//! * **Audited without content.** Captures are audited with the app's bundle id and the text
//!   length, never the text.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use log::warn;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::Timestamp;
use lai_contracts::components::screen::{
    hash_distance, FrontmostApp, HelperCaptureRequest, NativePermission, NativePermissions,
    ScreenCaptureInfo, ScreenCaptureOutcome, ScreenContext, ScreenContextSource, ScreenCounters,
    ScreenHelper, ScreenHelperLauncher, ScreenPermissionState, ScreenStatus, MAX_SCREEN_HISTORY,
    MAX_SCREEN_TEXT_CHARS, PHASH_UNCHANGED_DISTANCE,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::{json_map, JsonValue};

use crate::util::truthy;

/// Reads a setting value on every use.
pub type SettingSource = Arc<dyn Fn(&str) -> JsonValue + Send + Sync>;
/// The current time (tests move it).
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

pub const ENABLED_KEY: &str = "screen.capture_enabled";
pub const EXCLUDED_KEY: &str = "screen.excluded_apps";
pub const REDACT_KEY: &str = "screen.redact_secure_fields";
pub const RETENTION_KEY: &str = "screen.retention_hours";
pub const INTERVAL_KEY: &str = "screen.capture_interval_seconds";
/// Error `details.reason` when capture is off.
pub const REASON_DISABLED: &str = "screen_capture_disabled";
/// Error `details.reason` when a TCC permission is missing.
pub const REASON_NOT_GRANTED: &str = "permission_not_granted";
/// How often the loop re-reads the settings while idle.
const IDLE_TICK: Duration = Duration::from_secs(5);
/// The same while capture is off: turning it on wakes the loop, so this is only a safety net.
const OFF_TICK: Duration = Duration::from_secs(300);
/// A manual capture (interval 0) stays usable for prompts this long.
const MANUAL_FRESH_SECONDS: f64 = 600.0;
const ACTOR: &str = "screen";

/// The text the model sees: lines trimmed, runs of blank lines collapsed, at most
/// [`MAX_SCREEN_TEXT_CHARS`] characters.
pub fn normalize_text(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut blank = false;
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if !blank && !lines.is_empty() {
                lines.push(String::new());
            }
            blank = true;
        } else {
            lines.push(line);
            blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let joined = lines.join("\n");
    joined
        .chars()
        .take(MAX_SCREEN_TEXT_CHARS as usize)
        .collect()
}

/// SHA-256 (hex) of the normalized text.
pub fn content_hash(normalized: &str) -> String {
    hex::encode(Sha256::digest(normalized.as_bytes()))
}

/// Whether `bundle_id` is in the exclusion list (case-insensitive, exact).
pub fn is_excluded(excluded: &[String], app: &FrontmostApp) -> bool {
    match app.bundle_id.as_deref() {
        Some(id) => excluded.iter().any(|e| e.eq_ignore_ascii_case(id)),
        None => false,
    }
}

#[derive(Clone)]
struct Kept {
    info: ScreenCaptureInfo,
    text: Option<String>,
}

#[derive(Default)]
struct State {
    history: VecDeque<Kept>,
    /// Hashes of the newest kept frame (kept after its text is discarded, for deduplication).
    last_hashes: Option<(String, String)>,
    counters: ScreenCounters,
    last_error: Option<String>,
    permissions: Option<NativePermissions>,
    last_attempt: Option<Timestamp>,
}

/// One capture attempt's result.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureResult {
    pub outcome: ScreenCaptureOutcome,
    pub capture: Option<ScreenCaptureInfo>,
    pub text: Option<String>,
    pub frontmost_app: Option<String>,
}

struct Inner {
    launcher: Option<Arc<dyn ScreenHelperLauncher>>,
    setting: SettingSource,
    audit: Arc<dyn AuditSink>,
    clock: Clock,
    helper: tokio::sync::Mutex<Option<Arc<dyn ScreenHelper>>>,
    /// Pid of the running helper, readable without awaiting.
    helper_pid: Mutex<Option<i64>>,
    capture_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    wake: Notify,
    loop_task: Mutex<Option<JoinHandle<()>>>,
}

/// The Screen Engine. Cheap to clone (shared state).
#[derive(Clone)]
pub struct ScreenService {
    inner: Arc<Inner>,
}

impl ScreenService {
    pub fn new(
        launcher: Option<Arc<dyn ScreenHelperLauncher>>,
        setting: SettingSource,
        audit: Arc<dyn AuditSink>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                launcher,
                setting,
                audit,
                clock: Arc::new(Timestamp::now),
                helper: tokio::sync::Mutex::new(None),
                helper_pid: Mutex::new(None),
                capture_lock: tokio::sync::Mutex::new(()),
                state: Mutex::new(State::default()),
                wake: Notify::new(),
                loop_task: Mutex::new(None),
            }),
        }
    }

    /// Replace the clock (tests). Must be called before the service is shared.
    pub fn with_clock(self, clock: Clock) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_clock must be called before the service is shared"));
        inner.clock = clock;
        Self {
            inner: Arc::new(inner),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> Timestamp {
        (self.inner.clock)()
    }

    // ------------------------------------------------------------------ settings

    pub fn enabled(&self) -> bool {
        truthy(&(self.inner.setting)(ENABLED_KEY))
    }

    fn excluded(&self) -> Vec<String> {
        match (self.inner.setting)(EXCLUDED_KEY) {
            JsonValue::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn redact(&self) -> bool {
        truthy(&(self.inner.setting)(REDACT_KEY))
    }

    fn retention_hours(&self) -> i64 {
        (self.inner.setting)(RETENTION_KEY)
            .as_i64()
            .unwrap_or(0)
            .max(0)
    }

    fn interval_seconds(&self) -> i64 {
        (self.inner.setting)(INTERVAL_KEY)
            .as_i64()
            .unwrap_or(0)
            .max(0)
    }

    /// Wake the background loop (a setting changed).
    pub fn settings_changed(&self, keys: &[String]) {
        if keys.iter().any(|k| k.starts_with("screen.")) {
            self.inner.wake.notify_one();
        }
    }

    // ------------------------------------------------------------------ helper lifetime

    /// The running helper's pid (`None` when no helper runs).
    pub fn helper_pid(&self) -> Option<i64> {
        *self
            .inner
            .helper_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn disabled_error() -> LaiError {
        LaiError::permission_denied("screen capture is turned off (screen.capture_enabled)")
            .detail("reason", REASON_DISABLED)
    }

    /// The running helper, started if needed. Never starts one while capture is off.
    async fn ensure_helper(&self) -> LaiResult<Arc<dyn ScreenHelper>> {
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        let mut slot = self.inner.helper.lock().await;
        if let Some(helper) = slot.as_ref() {
            if helper.is_running() {
                return Ok(helper.clone());
            }
            helper.stop().await;
            *slot = None;
            *self
                .inner
                .helper_pid
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        let Some(launcher) = &self.inner.launcher else {
            return Err(
                LaiError::not_found("the screen helper (LAINativeHelper) was not found").detail(
                    "hint",
                    "build it with `swift build` in apps/macos or set LAI_NATIVE_HELPER",
                ),
            );
        };
        // The switch may have been turned off while waiting for the lock.
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        let helper = launcher.launch().await?;
        // The switch may have been turned off while the helper was starting: stop it at once and
        // keep nothing (P5-M3).
        if !self.enabled() {
            helper.stop().await;
            return Err(Self::disabled_error());
        }
        *self
            .inner
            .helper_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = helper.pid();
        *slot = Some(helper.clone());
        drop(slot);
        self.audit(
            "screen.helper_started",
            AuditOutcome::Success,
            json_map! {"pid" => helper.pid()},
        )
        .await;
        Ok(helper)
    }

    /// Stop the helper if one runs; `true` if one was stopped.
    pub async fn stop_helper(&self) -> bool {
        let helper = self.inner.helper.lock().await.take();
        *self
            .inner
            .helper_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let Some(helper) = helper else {
            return false;
        };
        let pid = helper.pid();
        helper.stop().await;
        self.state().permissions = None;
        self.audit(
            "screen.helper_stopped",
            AuditOutcome::Success,
            json_map! {"pid" => pid},
        )
        .await;
        true
    }

    /// Enforce the switch now: with capture off, stop the helper and discard every capture.
    pub async fn apply(&self) {
        if !self.enabled() {
            self.stop_helper().await;
            let mut state = self.state();
            state.history.clear();
            state.last_hashes = None;
            state.permissions = None;
        }
        self.prune();
    }

    // ------------------------------------------------------------------ capture

    fn record_failure(&self, err: &LaiError) {
        let mut state = self.state();
        state.counters.failed += 1;
        state.last_error = Some(err.message.chars().take(2000).collect());
    }

    async fn checked_permissions(
        &self,
        helper: &Arc<dyn ScreenHelper>,
    ) -> LaiResult<NativePermissions> {
        let permissions = helper.permissions().await?;
        self.state().permissions = Some(permissions);
        let missing = if !permissions.screen_recording {
            Some(NativePermission::ScreenRecording)
        } else if self.redact() && !permissions.accessibility {
            Some(NativePermission::Accessibility)
        } else {
            None
        };
        if let Some(permission) = missing {
            let message = match permission {
                NativePermission::ScreenRecording => {
                    "Screen Recording permission is not granted to the screen helper"
                }
                NativePermission::Accessibility => {
                    "Accessibility permission is needed to black out password fields \
                     (or turn off screen.redact_secure_fields)"
                }
            };
            return Err(LaiError::permission_denied(message)
                .detail("reason", REASON_NOT_GRANTED)
                .detail("permission", permission.as_str())
                .detail("settings_url", permission.settings_url()));
        }
        Ok(permissions)
    }

    /// One capture attempt (`trigger`: `user` or `interval`), following the privacy rules above.
    pub async fn capture(&self, trigger: &str) -> LaiResult<CaptureResult> {
        let _guard = self.inner.capture_lock.lock().await;
        self.state().last_attempt = Some(self.now());
        let result = self.capture_locked(trigger).await;
        // A capture interrupted because the switch went off is reported as "disabled", not as a
        // failure (P5-M3).
        let result = match result {
            Err(_) if !self.enabled() => Err(Self::disabled_error()),
            other => other,
        };
        if let Err(err) = &result {
            if err
                .details
                .get("reason")
                .and_then(JsonValue::as_str)
                .is_some_and(|r| r == REASON_DISABLED)
            {
                return result;
            }
            self.record_failure(err);
            // A helper that died is dropped so the next attempt starts a fresh one.
            let mut slot = self.inner.helper.lock().await;
            if slot.as_ref().is_some_and(|h| !h.is_running()) {
                *slot = None;
                *self
                    .inner
                    .helper_pid
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        result
    }

    async fn capture_locked(&self, trigger: &str) -> LaiResult<CaptureResult> {
        let helper = self.ensure_helper().await?;
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        self.checked_permissions(&helper).await?;
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        let excluded = self.excluded();
        // Exclusion before reading: no capture request is sent for an excluded frontmost app.
        let front = helper.frontmost().await?;
        if is_excluded(&excluded, &front) {
            return Ok(self.excluded_result(trigger, front).await);
        }
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        let previous_hash = self.state().last_hashes.as_ref().map(|(p, _)| p.clone());
        let captured = helper
            .capture(HelperCaptureRequest {
                excluded_bundle_ids: excluded.clone(),
                redact_secure_fields: self.redact(),
                extract_text: true,
                previous_hash: previous_hash.clone(),
                unchanged_distance: PHASH_UNCHANGED_DISTANCE,
                max_text_chars: MAX_SCREEN_TEXT_CHARS,
            })
            .await?;
        // Re-check: the user may have switched to an excluded app while the frame was taken.
        if captured.outcome == ScreenCaptureOutcome::Excluded
            || is_excluded(&excluded, &captured.frontmost)
        {
            return Ok(self.excluded_result(trigger, captured.frontmost).await);
        }
        // Capture may have been switched off meanwhile: keep nothing.
        if !self.enabled() {
            return Err(Self::disabled_error());
        }
        let frontmost_app = captured.frontmost.bundle_id.clone();
        let phash = captured
            .perceptual_hash
            .clone()
            .filter(|h| hash_distance(h, h).is_some())
            .ok_or_else(|| LaiError::internal("the screen helper returned no valid frame hash"))?;
        let near_previous = previous_hash
            .as_deref()
            .and_then(|p| hash_distance(p, &phash))
            .is_some_and(|d| d <= PHASH_UNCHANGED_DISTANCE);
        if captured.outcome == ScreenCaptureOutcome::Unchanged || near_previous {
            return Ok(self.unchanged_result(frontmost_app));
        }
        let text = normalize_text(captured.text.as_deref().unwrap_or(""));
        let hash = content_hash(&text);
        let same_text = self
            .state()
            .last_hashes
            .as_ref()
            .is_some_and(|(_, c)| *c == hash);
        if same_text {
            // The picture changed but the text did not: remember the new picture only.
            if let Some(hashes) = self.state().last_hashes.as_mut() {
                hashes.0 = phash;
            }
            return Ok(self.unchanged_result(frontmost_app));
        }
        let info = ScreenCaptureInfo {
            id: Uuid::new_v4(),
            captured_at: self.now(),
            display_id: captured.display_id.unwrap_or(0),
            width: captured.width.unwrap_or(0).max(0),
            height: captured.height.unwrap_or(0).max(0),
            app_bundle_id: captured.frontmost.bundle_id.clone(),
            app_name: captured.frontmost.name.clone(),
            text_chars: text.chars().count() as i64,
            content_hash: hash.clone(),
            perceptual_hash: phash.clone(),
            redacted_fields: captured.redacted_fields.max(0),
            used_in_prompt: false,
        };
        {
            let mut state = self.state();
            state.counters.captured += 1;
            state.last_error = None;
            state.last_hashes = Some((phash, hash));
            if self.retention_hours() == 0 {
                // Nothing older than the newest capture is kept.
                state.history.clear();
            }
            state.history.push_back(Kept {
                info: info.clone(),
                text: Some(text.clone()),
            });
            while state.history.len() > MAX_SCREEN_HISTORY {
                state.history.pop_front();
            }
        }
        self.prune();
        self.audit(
            "screen.capture",
            AuditOutcome::Success,
            json_map! {
                "trigger" => trigger,
                "app" => info.app_bundle_id.clone(),
                "text_chars" => info.text_chars,
                "redacted_fields" => info.redacted_fields,
            },
        )
        .await;
        Ok(CaptureResult {
            outcome: ScreenCaptureOutcome::Captured,
            capture: Some(info),
            text: Some(text),
            frontmost_app,
        })
    }

    async fn excluded_result(&self, trigger: &str, front: FrontmostApp) -> CaptureResult {
        self.state().counters.excluded += 1;
        self.audit(
            "screen.capture_skipped",
            AuditOutcome::Denied,
            json_map! {"trigger" => trigger, "reason" => "excluded_app", "app" => front.bundle_id.clone()},
        )
        .await;
        CaptureResult {
            outcome: ScreenCaptureOutcome::Excluded,
            capture: None,
            text: None,
            frontmost_app: front.bundle_id,
        }
    }

    fn unchanged_result(&self, frontmost_app: Option<String>) -> CaptureResult {
        let mut state = self.state();
        state.counters.unchanged += 1;
        state.last_error = None;
        let last = state.history.back().cloned();
        CaptureResult {
            outcome: ScreenCaptureOutcome::Unchanged,
            capture: last.as_ref().map(|k| k.info.clone()),
            text: last.and_then(|k| k.text),
            frontmost_app,
        }
    }

    /// Drop captures older than `screen.retention_hours` (with 0: those already used).
    pub fn prune(&self) {
        let hours = self.retention_hours();
        let now = self.now();
        let mut state = self.state();
        if hours == 0 {
            state
                .history
                .retain(|k| !k.info.used_in_prompt && k.text.is_some());
        } else {
            let max_age = hours as f64 * 3600.0;
            state
                .history
                .retain(|k| now.seconds_since(&k.info.captured_at) <= max_age);
        }
    }

    /// Discard every kept capture; returns how many there were.
    pub async fn clear_history(&self, actor: &str) -> i64 {
        let cleared = {
            let mut state = self.state();
            let n = state.history.len() as i64;
            state.history.clear();
            state.last_hashes = None;
            n
        };
        self.audit_as(
            "screen.history_cleared",
            actor,
            AuditOutcome::Success,
            json_map! {"cleared" => cleared},
        )
        .await;
        cleared
    }

    // ------------------------------------------------------------------ permissions

    /// Ask macOS for `permission` through the helper (capture must be on).
    pub async fn request_permission(
        &self,
        permission: NativePermission,
        actor: &str,
    ) -> LaiResult<bool> {
        let helper = self.ensure_helper().await?;
        let granted = helper.request_permission(permission).await?;
        if let Ok(permissions) = helper.permissions().await {
            self.state().permissions = Some(permissions);
        }
        self.audit_as(
            "screen.permission_requested",
            actor,
            if granted {
                AuditOutcome::Success
            } else {
                AuditOutcome::Denied
            },
            json_map! {"permission" => permission.as_str()},
        )
        .await;
        Ok(granted)
    }

    // ------------------------------------------------------------------ status

    /// The Screen Engine's state. With capture on, the helper is started (lazily) so its
    /// permissions can be shown; with capture off, no helper is started.
    pub async fn status(&self) -> ScreenStatus {
        self.apply().await;
        if self.enabled() {
            // Only an available helper is started/asked. A missing helper executable is shown as
            // `available: false`, not as a repeated failure (P5-L1).
            let available = self
                .inner
                .launcher
                .as_ref()
                .and_then(|l| l.executable())
                .is_some();
            if available {
                match self.ensure_helper().await {
                    Ok(helper) => {
                        // A capture in progress owns the helper for up to a minute; report the
                        // cached permissions meanwhile instead of blocking behind it (P5-M4).
                        match self.inner.capture_lock.try_lock() {
                            Ok(_capture) => match helper.permissions().await {
                                Ok(p) => self.state().permissions = Some(p),
                                Err(err) => self.record_failure(&err),
                            },
                            Err(_) => {}
                        }
                    }
                    Err(err) => {
                        let disabled = err
                            .details
                            .get("reason")
                            .and_then(JsonValue::as_str)
                            .is_some_and(|r| r == REASON_DISABLED);
                        if !disabled {
                            self.record_failure(&err);
                        }
                    }
                }
            }
        }
        self.snapshot()
    }

    /// The state without touching the helper.
    pub fn snapshot(&self) -> ScreenStatus {
        let executable = self.inner.launcher.as_ref().and_then(|l| l.executable());
        let pid = self.helper_pid();
        let state = self.state();
        let permissions = match (&state.permissions, pid) {
            (Some(p), Some(_)) => ScreenPermissionState {
                screen_recording: Some(p.screen_recording),
                accessibility: Some(p.accessibility),
            },
            _ => ScreenPermissionState::default(),
        };
        ScreenStatus {
            enabled: self.enabled(),
            available: executable.is_some(),
            executable,
            helper_running: pid.is_some(),
            helper_pid: pid,
            permissions,
            capture_interval_seconds: self.interval_seconds(),
            retention_hours: self.retention_hours(),
            history: state.history.len() as i64,
            last_capture: state.history.back().map(|k| k.info.clone()),
            last_error: state.last_error.clone(),
            counters: state.counters.clone(),
        }
    }

    fn fresh_for_seconds(&self) -> f64 {
        let interval = self.interval_seconds();
        if interval == 0 {
            MANUAL_FRESH_SECONDS
        } else {
            (interval as f64 * 3.0).max(60.0)
        }
    }

    // ------------------------------------------------------------------ background loop

    fn due(&self) -> Option<Duration> {
        let interval = self.interval_seconds();
        if interval == 0 || !self.enabled() {
            return None;
        }
        let last = self.state().last_attempt;
        let elapsed = last.map_or(f64::MAX, |t| self.now().seconds_since(&t).max(0.0));
        let left = interval as f64 - elapsed;
        Some(Duration::from_secs_f64(left.max(0.0)))
    }

    async fn run_loop(self) {
        loop {
            self.apply().await;
            let wait = match self.due() {
                Some(left) if left.is_zero() => {
                    if let Err(err) = self.capture("interval").await {
                        warn!(target: "lai_core.application.screen", "screen capture failed: {}", err.message);
                    }
                    continue;
                }
                Some(left) => left.min(IDLE_TICK),
                None if !self.enabled() => OFF_TICK,
                None => IDLE_TICK,
            };
            tokio::select! {
                _ = self.inner.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    // ------------------------------------------------------------------ audit

    async fn audit(&self, event: &str, outcome: AuditOutcome, details: lai_contracts::JsonMap) {
        self.audit_as(event, ACTOR, outcome, details).await;
    }

    async fn audit_as(
        &self,
        event: &str,
        actor: &str,
        outcome: AuditOutcome,
        details: lai_contracts::JsonMap,
    ) {
        let mut e = AuditEvent::new(event, actor, outcome);
        e.details = details;
        if let Err(err) = self.inner.audit.record(e).await {
            warn!(target: "lai_core.application.screen", "audit failed: {}", err.message);
        }
    }
}

impl ScreenService {
    /// The newest kept capture with text, however old (an `unchanged` capture confirms that it
    /// still shows the screen); `None` with capture off.
    pub fn latest_context(&self) -> Option<ScreenContext> {
        if !self.enabled() {
            return None;
        }
        self.prune();
        let state = self.state();
        let kept = state.history.back()?;
        let text = kept.text.as_ref().filter(|t| !t.is_empty())?;
        Some(ScreenContext {
            capture_id: kept.info.id,
            captured_at: kept.info.captured_at,
            app_name: kept.info.app_name.clone(),
            app_bundle_id: kept.info.app_bundle_id.clone(),
            text: text.clone(),
        })
    }
}

#[async_trait]
impl ScreenContextSource for ScreenService {
    async fn peek_context(&self) -> Option<ScreenContext> {
        if !self.enabled() {
            return None;
        }
        self.prune();
        let fresh = self.fresh_for_seconds();
        let now = self.now();
        let state = self.state();
        let kept = state.history.back()?;
        let text = kept.text.as_ref().filter(|t| !t.is_empty())?;
        if now.seconds_since(&kept.info.captured_at) > fresh {
            return None;
        }
        Some(ScreenContext {
            capture_id: kept.info.id,
            captured_at: kept.info.captured_at,
            app_name: kept.info.app_name.clone(),
            app_bundle_id: kept.info.app_bundle_id.clone(),
            text: text.clone(),
        })
    }

    async fn mark_used(&self, capture_id: Uuid) {
        {
            let mut state = self.state();
            if let Some(kept) = state.history.iter_mut().find(|k| k.info.id == capture_id) {
                kept.info.used_in_prompt = true;
            }
        }
        // With retention 0 the text is discarded now.
        self.prune();
    }
}

#[async_trait]
impl Component for ScreenService {
    fn name(&self) -> &str {
        "screen"
    }

    async fn start(&self) -> LaiResult<()> {
        let task = tokio::spawn(self.clone().run_loop());
        if let Some(old) = self
            .inner
            .loop_task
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
            .loop_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.stop_helper().await;
        let mut state = self.state();
        state.history.clear();
        state.last_hashes = None;
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        let status = self.snapshot();
        if !status.enabled {
            HealthCheck::ok_with("capture off")
        } else if let Some(pid) = status.helper_pid {
            HealthCheck::ok_with(format!("capture on, helper pid {pid}"))
        } else if !status.available {
            HealthCheck::ok_with("capture on, helper not found")
        } else {
            HealthCheck::ok_with("capture on, helper not started")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_trims_and_collapses() {
        assert_eq!(
            normalize_text("  Hello   world \n\n\n  next\tline  \n\n"),
            "Hello world\n\nnext line"
        );
        assert_eq!(normalize_text("\n\n  \n"), "");
        let long = "가".repeat(30_000);
        assert_eq!(
            normalize_text(&long).chars().count(),
            MAX_SCREEN_TEXT_CHARS as usize
        );
    }

    #[test]
    fn content_hash_is_sha256_hex() {
        assert_eq!(
            content_hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn exclusion_matches_bundle_ids_case_insensitively() {
        let excluded = vec!["com.apple.Passwords".to_string()];
        let app = |id: Option<&str>| FrontmostApp {
            bundle_id: id.map(str::to_string),
            name: None,
            pid: None,
        };
        assert!(is_excluded(&excluded, &app(Some("com.apple.passwords"))));
        assert!(!is_excluded(&excluded, &app(Some("com.apple.Safari"))));
        assert!(!is_excluded(&excluded, &app(None)));
    }
}
