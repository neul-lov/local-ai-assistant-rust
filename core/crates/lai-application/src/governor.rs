//! The system Resource Governor (Phase 8).
//!
//! Samples system pressure from a [`PressureSource`] every `sample_interval` ([`IDLE_INTERVALS`]
//! times less often while there is nothing to throttle), classifies each sample, and moves between
//! `NOMINAL / REDUCED / CONSTRAINED / CRITICAL` with the 3/5 hysteresis of [`Hysteresis`]. The level's [`GovernorPolicy`] is what the throttled components read:
//!
//! * [`SystemGovernor::governed`] wraps the setting lookups of the scheduler, the Screen Engine,
//!   the browser manager, the context manager and the chat's background consolidation;
//! * [`SystemGovernor::pacing`] paces generations (`ModelService`);
//! * listeners ([`SystemGovernor::add_listener`]) are told of every level change so the components
//!   that cache or loop (scheduler, screen loop, browser sessions) apply it at once.
//!
//! `resources.adaptive_throttling` off: nothing is sampled (no helper process), the level is
//! NOMINAL and every value passes through unchanged. The governor never changes the model memory
//! budget, so the 15 GB model cap is the same at every level.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use log::{info, warn};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{JsonValue, Timestamp};
use lai_contracts::components::governor::{
    classify, governed_setting, other_gpu_utilization, policy_for, GovernorPending, GovernorPolicy,
    GovernorState, GovernorTransition, Hysteresis, InferencePacing, OwnPidsSource, PressureLevel,
    PressureSample, PressureSource,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::json_map;
use lai_contracts::lifecycle::{Component, HealthCheck};

pub const ENABLED_KEY: &str = "resources.adaptive_throttling";
const LOG_TARGET: &str = "lai_core.application.governor";
const ACTOR: &str = "resource_governor";
/// After this many failed reads in a row the level is no longer known: the governor goes back to
/// NOMINAL rather than keep throttling on a stale reading (e.g. the helper died while CRITICAL).
pub const FAILED_SAMPLES_TO_RELAX: i64 = 5;

/// While the machine is calm and the assistant does nothing, one sample in this many is taken: there
/// is nothing to throttle, and every sample wakes two processes. Work that begins takes one at once.
pub const IDLE_INTERVALS: u32 = 6;
/// Two looks at the state this close together mean that someone watches it (the open dashboard asks
/// every second), so it is kept fresh.
const WATCHED: Duration = Duration::from_secs(3);

/// Told `(from, to)` after every change of the level in force.
pub type LevelListener = Arc<dyn Fn(PressureLevel, PressureLevel) + Send + Sync>;
/// `resources.adaptive_throttling`, read on every use.
pub type EnabledSource = Arc<dyn Fn() -> bool + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;
/// Whether the assistant itself is running inference right now (its own GPU use).
pub type OwnInferenceSource = Arc<dyn Fn() -> bool + Send + Sync>;
/// Whether the assistant does anything at all right now.
pub type BusySource = Arc<dyn Fn() -> bool + Send + Sync>;

struct Core {
    hysteresis: Hysteresis,
    since: Timestamp,
    last_transition: Option<GovernorTransition>,
    sampled_level: Option<PressureLevel>,
    reasons: Vec<String>,
    signals: Option<PressureSample>,
    sampled_at: Option<Timestamp>,
    samples: i64,
    failed: i64,
    /// Failed reads since the last good one.
    failed_in_a_row: i64,
    last_error: Option<String>,
    /// Whether the last look at the setting found it on.
    enabled: bool,
}

struct Inner {
    source: Option<Arc<dyn PressureSource>>,
    enabled: EnabledSource,
    interval: Duration,
    clock: Clock,
    audit: Option<Arc<dyn AuditSink>>,
    core: Mutex<Core>,
    listeners: Mutex<Vec<LevelListener>>,
    own_inference: Mutex<Option<OwnInferenceSource>>,
    busy: Mutex<Option<BusySource>>,
    /// Whether the loop is waiting the long way (see [`IDLE_INTERVALS`]).
    resting: AtomicBool,
    /// The last look at the state, and the last one that came right after another.
    looked: Mutex<(Option<Instant>, Option<Instant>)>,
    wake: Notify,
    loop_task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct SystemGovernor {
    inner: Arc<Inner>,
}

impl SystemGovernor {
    /// `source`: `None` samples nothing (the level stays NOMINAL).
    pub fn new(
        source: Option<Arc<dyn PressureSource>>,
        enabled: EnabledSource,
        interval: Duration,
        audit: Option<Arc<dyn AuditSink>>,
    ) -> Self {
        Self::with_clock(source, enabled, interval, audit, Arc::new(Timestamp::now))
    }

    pub fn with_clock(
        source: Option<Arc<dyn PressureSource>>,
        enabled: EnabledSource,
        interval: Duration,
        audit: Option<Arc<dyn AuditSink>>,
        clock: Clock,
    ) -> Self {
        let now = clock();
        let on = enabled();
        Self {
            inner: Arc::new(Inner {
                source,
                enabled,
                interval,
                clock,
                audit,
                core: Mutex::new(Core {
                    hysteresis: Hysteresis::default(),
                    since: now,
                    last_transition: None,
                    sampled_level: None,
                    reasons: Vec::new(),
                    signals: None,
                    sampled_at: None,
                    samples: 0,
                    failed: 0,
                    failed_in_a_row: 0,
                    last_error: None,
                    enabled: on,
                }),
                listeners: Mutex::new(Vec::new()),
                own_inference: Mutex::new(None),
                busy: Mutex::new(None),
                resting: AtomicBool::new(false),
                looked: Mutex::new((None, None)),
                wake: Notify::new(),
                loop_task: Mutex::new(None),
            }),
        }
    }

    fn core(&self) -> std::sync::MutexGuard<'_, Core> {
        self.inner.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enabled(&self) -> bool {
        (self.inner.enabled)()
    }

    pub fn source_name(&self) -> &str {
        self.inner.source.as_ref().map_or("none", |s| s.name())
    }

    /// The level in force (NOMINAL while adaptive throttling is off).
    pub fn level(&self) -> PressureLevel {
        if !self.enabled() {
            return PressureLevel::Nominal;
        }
        self.core().hysteresis.level()
    }

    pub fn policy(&self) -> &'static GovernorPolicy {
        policy_for(self.level())
    }

    /// The value a throttled component sees for `key` (see [`governed_setting`]).
    /// Off: `raw` unchanged.
    pub fn governed(&self, key: &str, raw: &JsonValue) -> JsonValue {
        if !self.enabled() {
            return raw.clone();
        }
        governed_setting(self.policy(), key, raw)
    }

    /// Wrap a setting lookup so the throttled component reads governed values.
    pub fn govern<F>(&self, lookup: F) -> impl Fn(&str) -> JsonValue + Send + Sync + Clone
    where
        F: Fn(&str) -> JsonValue + Send + Sync + Clone,
    {
        let me = self.clone();
        move |key: &str| me.governed(key, &lookup(key))
    }

    pub fn pacing(&self) -> InferencePacing {
        InferencePacing::of(self.policy())
    }

    /// GPU: tell the governor when the assistant's own inference runs (so the device's GPU total
    /// is not mistaken for other apps' use) and which processes are its own (left out of the
    /// helper's per-process GPU accounting).
    pub fn set_own_activity(&self, inference: OwnInferenceSource, pids: OwnPidsSource) {
        *self
            .inner
            .own_inference
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(inference);
        if let Some(source) = &self.inner.source {
            source.set_own_pids(pids);
        }
    }

    /// Tell the governor how to see whether anything it could throttle is going on (a model or the
    /// browser is up, a task runs). Without it, it always samples at the full rate.
    pub fn set_busy_source(&self, busy: BusySource) {
        *self.inner.busy.lock().unwrap_or_else(|e| e.into_inner()) = Some(busy);
    }

    /// Work begins: take a sample now if the last one may be old.
    pub fn work_started(&self) {
        if self.inner.resting.swap(false, Ordering::SeqCst) {
            self.inner.wake.notify_one();
        }
    }

    /// Nothing to throttle and nothing to report: the machine is calm (by the last sample too, so a
    /// rise is followed at the full rate from its first sign) and the assistant does nothing.
    fn at_rest(&self) -> bool {
        let calm = {
            let core = self.core();
            core.hysteresis.level() == PressureLevel::Nominal
                && core.hysteresis.pending().is_none()
                && match core.failed_in_a_row {
                    0 => core.sampled_level == Some(PressureLevel::Nominal),
                    // No helper to ask: trying again and again does not help.
                    failed => failed >= FAILED_SAMPLES_TO_RELAX,
                }
        };
        let watched = {
            let looked = self.inner.looked.lock().unwrap_or_else(|e| e.into_inner());
            looked.1.is_some_and(|at| at.elapsed() < WATCHED)
        };
        let busy = self
            .inner
            .busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        calm && !watched && busy.is_some_and(|busy| !busy())
    }

    fn own_inference_active(&self) -> bool {
        let source = self
            .inner
            .own_inference
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // Unknown counts as active: a device total is then never taken for other apps' use.
        source.is_none_or(|active| active())
    }

    pub fn add_listener(&self, listener: LevelListener) {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    fn notify(&self, from: PressureLevel, to: PressureLevel) {
        let listeners: Vec<LevelListener> = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(from, to);
        }
    }

    async fn audit_transition(&self, transition: &GovernorTransition) {
        info!(
            target: LOG_TARGET,
            "resource governor {} -> {} ({})",
            transition.from,
            transition.to,
            transition.reasons.join(", ")
        );
        let Some(audit) = &self.inner.audit else {
            return;
        };
        let mut event = AuditEvent::new("resources.governor_level", ACTOR, AuditOutcome::Success);
        event.details = json_map! {
            "from" => transition.from.as_str(),
            "to" => transition.to.as_str(),
            "reasons" => transition.reasons.clone(),
        };
        if let Err(err) = audit.record(event).await {
            warn!(target: LOG_TARGET, "audit failed: {}", err.message);
        }
    }

    /// Count one sample (what the loop does with each reading). Returns the transition it
    /// completed, if any; listeners have been told by then.
    pub async fn observe(&self, mut sample: PressureSample) -> Option<GovernorTransition> {
        // The GPU signal is other apps' use: measured by the helper, or the device total read
        // while the assistant ran no inference itself; otherwise there is none (never a guess).
        sample.gpu_other_utilization = other_gpu_utilization(&sample, self.own_inference_active());
        let transition = {
            let now = (self.inner.clock)();
            let mut core = self.core();
            let (level, reasons) = classify(&sample);
            core.samples += 1;
            core.sampled_level = Some(level);
            core.reasons = reasons.clone();
            core.signals = Some(sample);
            core.sampled_at = Some(now);
            core.last_error = None;
            core.failed_in_a_row = 0;
            let changed = core.hysteresis.observe(level);
            changed.map(|(from, to)| {
                let t = GovernorTransition {
                    from,
                    to,
                    at: now,
                    reasons,
                };
                core.since = now;
                core.last_transition = Some(t.clone());
                t
            })
        };
        if let Some(t) = &transition {
            if self.enabled() {
                self.notify(t.from, t.to);
            }
            self.audit_transition(t).await;
        }
        transition
    }

    /// Read one sample from the source and count it. A failed read counts for nothing.
    pub async fn sample_once(&self) -> LaiResult<Option<GovernorTransition>> {
        let Some(source) = self.inner.source.clone() else {
            return Ok(None);
        };
        match source.sample().await {
            Ok(sample) => Ok(self.observe(sample).await),
            Err(err) => {
                let relaxed = {
                    let mut core = self.core();
                    core.failed += 1;
                    core.failed_in_a_row += 1;
                    core.last_error = Some(err.message.clone());
                    let from = core.hysteresis.level();
                    if core.failed_in_a_row >= FAILED_SAMPLES_TO_RELAX
                        && from != PressureLevel::Nominal
                    {
                        let now = (self.inner.clock)();
                        let t = GovernorTransition {
                            from,
                            to: PressureLevel::Nominal,
                            at: now,
                            reasons: vec![format!(
                                "{} pressure samples failed in a row",
                                core.failed_in_a_row
                            )],
                        };
                        core.hysteresis = Hysteresis::default();
                        core.sampled_level = None;
                        core.reasons.clear();
                        core.since = now;
                        core.last_transition = Some(t.clone());
                        Some(t)
                    } else {
                        None
                    }
                };
                if let Some(t) = relaxed {
                    warn!(target: LOG_TARGET, "pressure unknown, back to NOMINAL: {}", err.message);
                    if self.enabled() {
                        self.notify(t.from, t.to);
                    }
                    self.audit_transition(&t).await;
                }
                Err(err)
            }
        }
    }

    /// A setting changed: turning adaptive throttling off drops to NOMINAL at once (and stops the
    /// sampling helper); turning it on starts again from NOMINAL.
    pub fn settings_changed(&self, keys: &[String]) {
        if !keys.iter().any(|k| k == ENABLED_KEY) {
            return;
        }
        let on = self.enabled();
        let change = {
            let mut core = self.core();
            if core.enabled == on {
                None
            } else {
                core.enabled = on;
                let from = if on {
                    PressureLevel::Nominal
                } else {
                    core.hysteresis.level()
                };
                core.hysteresis = Hysteresis::default();
                core.sampled_level = None;
                core.reasons.clear();
                if from != PressureLevel::Nominal {
                    let now = (self.inner.clock)();
                    core.since = now;
                    core.last_transition = Some(GovernorTransition {
                        from,
                        to: PressureLevel::Nominal,
                        at: now,
                        reasons: vec![format!("{ENABLED_KEY}=off")],
                    });
                }
                Some(from)
            }
        };
        if let Some(from) = change {
            if from != PressureLevel::Nominal {
                self.notify(from, PressureLevel::Nominal);
            }
            if !on {
                if let Some(source) = self.inner.source.clone() {
                    tokio::spawn(async move { source.stop().await });
                }
            }
        }
        self.inner.wake.notify_one();
    }

    /// Someone looks at the state.
    fn look(&self) {
        let now = Instant::now();
        let watching = {
            let mut looked = self.inner.looked.lock().unwrap_or_else(|e| e.into_inner());
            let again = looked.0.is_some_and(|at| now - at < WATCHED);
            looked.0 = Some(now);
            if again {
                looked.1 = Some(now);
            }
            again
        };
        if watching {
            self.work_started();
        }
    }

    pub async fn state(&self) -> GovernorState {
        self.look();
        let helper_pid = match &self.inner.source {
            Some(source) => source.running_pid().await,
            None => None,
        };
        let enabled = self.enabled();
        let core = self.core();
        let level = if enabled {
            core.hysteresis.level()
        } else {
            PressureLevel::Nominal
        };
        GovernorState {
            enabled,
            level,
            since: core.since,
            last_transition: core.last_transition.clone(),
            sampled_level: core.sampled_level,
            reasons: core.reasons.clone(),
            signals: core.signals.clone(),
            sampled_at: core.sampled_at,
            pending: core.hysteresis.pending().filter(|_| enabled).map(
                |(toward, samples, needed)| GovernorPending {
                    toward,
                    samples,
                    needed,
                },
            ),
            source: self.source_name().to_string(),
            sample_interval_ms: self.inner.interval.as_millis() as i64,
            samples: core.samples,
            failed_samples: core.failed,
            last_error: core.last_error.clone(),
            helper_pid,
            policy: policy_for(level).clone(),
        }
    }

    async fn run_loop(self) {
        loop {
            if self.enabled() && self.inner.source.is_some() {
                if let Err(err) = self.sample_once().await {
                    warn!(target: LOG_TARGET, "pressure sample failed: {}", err.message);
                }
            }
            // In this order: work that begins in between either is seen here or wakes the loop.
            self.inner.resting.store(true, Ordering::SeqCst);
            let resting = self.at_rest();
            self.inner.resting.store(resting, Ordering::SeqCst);
            let wait = self.inner.interval * if resting { IDLE_INTERVALS } else { 1 };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.inner.wake.notified() => {}
            }
        }
    }
}

#[async_trait]
impl Component for SystemGovernor {
    fn name(&self) -> &str {
        "resource_governor"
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
        if let Some(source) = &self.inner.source {
            source.stop().await;
        }
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        if !self.enabled() {
            return HealthCheck::ok_with("adaptive throttling off");
        }
        let core = self.core();
        let mut detail = format!("{} ({})", core.hysteresis.level(), self.source_name());
        if let Some(err) = &core.last_error {
            detail.push_str(&format!("; last sample failed: {err}"));
        }
        // Throttling under load is the governor working, not a fault: always healthy.
        HealthCheck::ok_with(detail)
    }
}

// --------------------------------------------------------------------------- recorded source

/// Replays a recorded trace: a file of [`PressureSample`]s, one JSON object per line, in order,
/// the last one repeating. The file is read again on every sample, so a trace can be extended (or
/// replaced) while the core runs — how tests and diagnostics simulate memory or thermal load.
pub struct RecordedPressureSource {
    path: PathBuf,
    next: AtomicUsize,
    reads: AtomicUsize,
}

impl RecordedPressureSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            next: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        }
    }

    /// How many samples were asked for so far.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// Start the replay over (after the trace was replaced).
    pub fn rewind(&self) {
        self.next.store(0, Ordering::SeqCst);
    }
}

#[async_trait]
impl PressureSource for RecordedPressureSource {
    fn name(&self) -> &str {
        "recorded"
    }

    async fn sample(&self) -> LaiResult<PressureSample> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let text = tokio::fs::read_to_string(&self.path).await.map_err(|e| {
            LaiError::not_found("the recorded pressure trace could not be read")
                .detail("path", self.path.display().to_string())
                .detail("error", e.to_string())
        })?;
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        if lines.is_empty() {
            return Err(LaiError::not_found("the recorded pressure trace is empty")
                .detail("path", self.path.display().to_string()));
        }
        // At the end the last sample repeats; lines appended later are read next.
        let at = self.next.load(Ordering::SeqCst);
        let index = at.min(lines.len() - 1);
        self.next.store((at + 1).min(lines.len()), Ordering::SeqCst);
        serde_json::from_str(lines[index]).map_err(|e| {
            LaiError::validation("a recorded pressure sample is invalid")
                .detail("line", index + 1)
                .detail("error", e.to_string())
        })
    }
}
