//! System Resource Governor (Phase 8): system pressure → a level → a policy that throttles the
//! assistant's own work.
//!
//! * A [`PressureSample`] is what the native helper reads (`system.pressure`): memory pressure and
//!   free memory, CPU load, thermal state and the power source.
//! * [`classify`] turns one sample into a [`PressureLevel`] (`NOMINAL < REDUCED < CONSTRAINED <
//!   CRITICAL`) plus the reasons for it.
//! * [`Hysteresis`] makes that level stable: **escalate after 3 consecutive samples above the
//!   current level** (to the lowest level among those 3), **de-escalate after 5 consecutive samples
//!   below it** (to the highest level among those 5). A sample at the current level, or on the
//!   other side of it, restarts the count. A sample that could not be read counts for nothing.
//! * [`POLICY_TABLE`] says what each level allows; [`governed_setting`] applies it to the setting
//!   values the throttled components read, and [`InferencePacing`] to generations.
//!
//! The governor only ever *lowers* what a component may use: every governed value is at most the
//! user's own setting. It never touches `resources.model_memory_budget_bytes`, so the strict 15 GB
//! model-memory cap (`MODEL_MEMORY_HARD_CAP_BYTES`, enforced by the model-memory governor) holds at
//! every level.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::base::{JsonValue, Timestamp};
use crate::errors::LaiResult;

crate::str_enum! {
    /// How hard the governor throttles. Ordered: `Nominal < Reduced < Constrained < Critical`.
    pub enum PressureLevel {
        Nominal = "nominal",
        Reduced = "reduced",
        Constrained = "constrained",
        Critical = "critical",
    }
}

crate::str_enum! {
    /// The kernel's memory-pressure level (`kern.memorystatus_vm_pressure_level`).
    pub enum MemoryPressure {
        Normal = "normal",
        Warning = "warning",
        Critical = "critical",
    }
}

crate::str_enum! {
    /// `ProcessInfo.thermalState`.
    pub enum ThermalState {
        Nominal = "nominal",
        Fair = "fair",
        Serious = "serious",
        Critical = "critical",
    }
}

crate::str_enum! {
    /// Where power comes from (IOKit power sources).
    pub enum PowerSource {
        Ac = "ac",
        Battery = "battery",
        Unknown = "unknown",
    }
}

/// One reading of the system's state (the helper's `system.pressure` answer).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PressureSample {
    pub memory_pressure: MemoryPressure,
    pub memory_total_bytes: i64,
    /// Free + inactive + purgeable + speculative pages (what can be had without swapping).
    pub memory_available_bytes: i64,
    /// One-minute load average divided by the active processor count (1.0 = every core busy).
    pub cpu_load: f64,
    pub thermal_state: ThermalState,
    pub power_source: PowerSource,
    /// 0..=100 when there is a battery.
    pub battery_percent: Option<i64>,
    pub low_power_mode: bool,
}

impl PressureSample {
    /// A calm machine on AC power (tests and recorded traces start from it).
    pub fn calm() -> Self {
        Self {
            memory_pressure: MemoryPressure::Normal,
            memory_total_bytes: 32 * 1024 * 1024 * 1024,
            memory_available_bytes: 20 * 1024 * 1024 * 1024,
            cpu_load: 0.2,
            thermal_state: ThermalState::Nominal,
            power_source: PowerSource::Ac,
            battery_percent: None,
            low_power_mode: false,
        }
    }

    /// Available memory as a fraction of the total (1.0 when the total is unknown).
    pub fn available_fraction(&self) -> f64 {
        if self.memory_total_bytes <= 0 {
            return 1.0;
        }
        (self.memory_available_bytes.max(0) as f64 / self.memory_total_bytes as f64).min(1.0)
    }
}

// --------------------------------------------------------------------------- classification

/// Free memory below this fraction of the total → REDUCED / CONSTRAINED / CRITICAL.
pub const AVAILABLE_REDUCED: f64 = 0.20;
pub const AVAILABLE_CONSTRAINED: f64 = 0.10;
pub const AVAILABLE_CRITICAL: f64 = 0.05;
/// CPU load (per core) at or above this → REDUCED / CONSTRAINED.
pub const CPU_REDUCED: f64 = 0.85;
pub const CPU_CONSTRAINED: f64 = 1.50;
/// On battery at or below this charge → CONSTRAINED / CRITICAL.
pub const BATTERY_CONSTRAINED_PERCENT: i64 = 20;
pub const BATTERY_CRITICAL_PERCENT: i64 = 5;

/// The level one sample asks for, with the signals behind it (the worst signal wins).
///
/// | signal | REDUCED | CONSTRAINED | CRITICAL |
/// |---|---|---|---|
/// | memory pressure | | warning | critical |
/// | available memory | < 20 % | < 10 % | < 5 % |
/// | CPU load per core | ≥ 0.85 | ≥ 1.5 | |
/// | thermal state | fair | serious | critical |
/// | power | on battery, Low Power Mode | battery ≤ 20 % | battery ≤ 5 % |
pub fn classify(sample: &PressureSample) -> (PressureLevel, Vec<String>) {
    use PressureLevel::*;
    let mut found: Vec<(PressureLevel, String)> = Vec::new();
    match sample.memory_pressure {
        MemoryPressure::Critical => found.push((Critical, "memory_pressure=critical".into())),
        MemoryPressure::Warning => found.push((Constrained, "memory_pressure=warning".into())),
        MemoryPressure::Normal => {}
    }
    let available = sample.available_fraction();
    let percent = (available * 100.0).round() as i64;
    if available < AVAILABLE_CRITICAL {
        found.push((Critical, format!("memory_available={percent}%")));
    } else if available < AVAILABLE_CONSTRAINED {
        found.push((Constrained, format!("memory_available={percent}%")));
    } else if available < AVAILABLE_REDUCED {
        found.push((Reduced, format!("memory_available={percent}%")));
    }
    let load = format!("cpu_load={:.2}", sample.cpu_load);
    if sample.cpu_load >= CPU_CONSTRAINED {
        found.push((Constrained, load));
    } else if sample.cpu_load >= CPU_REDUCED {
        found.push((Reduced, load));
    }
    match sample.thermal_state {
        ThermalState::Critical => found.push((Critical, "thermal=critical".into())),
        ThermalState::Serious => found.push((Constrained, "thermal=serious".into())),
        ThermalState::Fair => found.push((Reduced, "thermal=fair".into())),
        ThermalState::Nominal => {}
    }
    if sample.power_source == PowerSource::Battery {
        match sample.battery_percent {
            Some(p) if p <= BATTERY_CRITICAL_PERCENT => {
                found.push((Critical, format!("battery={p}%")))
            }
            Some(p) if p <= BATTERY_CONSTRAINED_PERCENT => {
                found.push((Constrained, format!("battery={p}%")))
            }
            _ => found.push((Reduced, "on_battery".into())),
        }
    }
    if sample.low_power_mode {
        found.push((Reduced, "low_power_mode".into()));
    }
    let level = found.iter().map(|(l, _)| *l).max().unwrap_or(Nominal);
    let reasons = found
        .into_iter()
        .filter(|(l, _)| *l == level)
        .map(|(_, r)| r)
        .collect();
    (level, reasons)
}

// --------------------------------------------------------------------------- hysteresis

/// Consecutive samples above the current level needed to escalate.
pub const ESCALATE_AFTER: u32 = 3;
/// Consecutive samples below the current level needed to de-escalate.
pub const DEESCALATE_AFTER: u32 = 5;

/// The 3/5 hysteresis rule (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hysteresis {
    level: PressureLevel,
    above: u32,
    above_min: PressureLevel,
    below: u32,
    below_max: PressureLevel,
}

impl Default for Hysteresis {
    fn default() -> Self {
        Self::new(PressureLevel::Nominal)
    }
}

impl Hysteresis {
    pub fn new(level: PressureLevel) -> Self {
        Self {
            level,
            above: 0,
            above_min: PressureLevel::Critical,
            below: 0,
            below_max: PressureLevel::Nominal,
        }
    }

    pub fn level(&self) -> PressureLevel {
        self.level
    }

    /// The change being counted toward: `(level it would move to, samples so far, samples needed)`.
    pub fn pending(&self) -> Option<(PressureLevel, u32, u32)> {
        if self.above > 0 {
            Some((self.above_min, self.above, ESCALATE_AFTER))
        } else if self.below > 0 {
            Some((self.below_max, self.below, DEESCALATE_AFTER))
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.above = 0;
        self.above_min = PressureLevel::Critical;
        self.below = 0;
        self.below_max = PressureLevel::Nominal;
    }

    /// Count one classified sample; `Some((from, to))` when the level changes.
    pub fn observe(&mut self, sampled: PressureLevel) -> Option<(PressureLevel, PressureLevel)> {
        let from = self.level;
        if sampled > self.level {
            self.below = 0;
            self.below_max = PressureLevel::Nominal;
            self.above += 1;
            self.above_min = self.above_min.min(sampled);
            if self.above >= ESCALATE_AFTER {
                self.level = self.above_min;
                self.reset();
                return Some((from, self.level));
            }
        } else if sampled < self.level {
            self.above = 0;
            self.above_min = PressureLevel::Critical;
            self.below += 1;
            self.below_max = self.below_max.max(sampled);
            if self.below >= DEESCALATE_AFTER {
                self.level = self.below_max;
                self.reset();
                return Some((from, self.level));
            }
        } else {
            self.reset();
        }
        None
    }
}

// --------------------------------------------------------------------------- policy

/// What one level allows. Every value only ever lowers what the user's settings allow.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorPolicy {
    pub level: PressureLevel,
    /// Inference pacing: wait this long before each generation starts.
    pub inference_delay_ms: i64,
    /// Inference pacing: a reply may use this fraction of its token limit.
    pub max_response_fraction: f64,
    /// Context budget scaling: fraction of `memory.context_token_budget` (never below 4 000).
    pub context_budget_fraction: f64,
    /// Background memory consolidation at the prepare threshold (the urgent, in-line
    /// consolidation that keeps a session within its context still runs).
    pub background_consolidation: bool,
    /// Upper bound on `scheduler.max_concurrent_tasks`.
    pub scheduler_max_concurrent: i64,
    /// `screen.capture_interval_seconds` is multiplied by this (capped at 3 600); 0 pauses periodic
    /// capture (captures asked for by the user still work).
    pub screen_interval_multiplier: i64,
    /// Upper bound on `browser.max_sessions`.
    pub browser_max_sessions: i64,
    /// Fraction of `browser.memory_limit_mb` (never below 256 MB).
    pub browser_memory_fraction: f64,
}

/// The policy of each level, in level order.
pub const POLICY_TABLE: [GovernorPolicy; 4] = [
    GovernorPolicy {
        level: PressureLevel::Nominal,
        inference_delay_ms: 0,
        max_response_fraction: 1.0,
        context_budget_fraction: 1.0,
        background_consolidation: true,
        scheduler_max_concurrent: 4,
        screen_interval_multiplier: 1,
        browser_max_sessions: 8,
        browser_memory_fraction: 1.0,
    },
    GovernorPolicy {
        level: PressureLevel::Reduced,
        inference_delay_ms: 250,
        max_response_fraction: 1.0,
        context_budget_fraction: 0.75,
        background_consolidation: true,
        scheduler_max_concurrent: 2,
        screen_interval_multiplier: 2,
        browser_max_sessions: 2,
        browser_memory_fraction: 1.0,
    },
    GovernorPolicy {
        level: PressureLevel::Constrained,
        inference_delay_ms: 1000,
        max_response_fraction: 0.5,
        context_budget_fraction: 0.5,
        background_consolidation: false,
        scheduler_max_concurrent: 1,
        screen_interval_multiplier: 4,
        browser_max_sessions: 1,
        browser_memory_fraction: 0.75,
    },
    GovernorPolicy {
        level: PressureLevel::Critical,
        inference_delay_ms: 3000,
        max_response_fraction: 0.25,
        context_budget_fraction: 0.25,
        background_consolidation: false,
        scheduler_max_concurrent: 1,
        screen_interval_multiplier: 0,
        browser_max_sessions: 1,
        browser_memory_fraction: 0.5,
    },
];

pub fn policy_for(level: PressureLevel) -> &'static GovernorPolicy {
    &POLICY_TABLE[level as usize]
}

/// Floors that keep governed values valid for their settings.
pub const MIN_CONTEXT_BUDGET_TOKENS: i64 = 4_000;
pub const MIN_BROWSER_MEMORY_MB: i64 = 256;
pub const MAX_SCREEN_INTERVAL_SECONDS: i64 = 3_600;
/// The shortest reply pacing leaves.
pub const MIN_RESPONSE_TOKENS: i64 = 16;

/// Setting keys the governor adjusts (every other key passes through unchanged). Each governed
/// value means less work than the setting: a smaller count, budget or limit, a longer capture
/// interval (or none), a background job turned off.
pub const GOVERNED_KEYS: &[&str] = &[
    "memory.context_token_budget",
    "memory.auto_consolidate",
    "scheduler.max_concurrent_tasks",
    "screen.capture_interval_seconds",
    "browser.max_sessions",
    "browser.memory_limit_mb",
];

fn scaled(raw: i64, fraction: f64, floor: i64) -> i64 {
    ((raw as f64 * fraction).floor() as i64).max(floor).min(raw)
}

/// The value a throttled component sees for `key` when the user's setting is `raw`: never more
/// work than `raw` asks for (see [`GOVERNED_KEYS`]).
pub fn governed_setting(policy: &GovernorPolicy, key: &str, raw: &JsonValue) -> JsonValue {
    let int = raw.as_i64();
    match (key, int) {
        ("memory.context_token_budget", Some(v)) => json!(scaled(
            v,
            policy.context_budget_fraction,
            MIN_CONTEXT_BUDGET_TOKENS
        )),
        ("scheduler.max_concurrent_tasks", Some(v)) => {
            json!(v.min(policy.scheduler_max_concurrent.max(1)))
        }
        ("screen.capture_interval_seconds", Some(v)) => {
            if v <= 0 {
                json!(v)
            } else if policy.screen_interval_multiplier <= 0 {
                json!(0)
            } else {
                json!(v
                    .saturating_mul(policy.screen_interval_multiplier)
                    .min(MAX_SCREEN_INTERVAL_SECONDS)
                    .max(v))
            }
        }
        ("browser.max_sessions", Some(v)) => json!(v.min(policy.browser_max_sessions.max(1))),
        ("browser.memory_limit_mb", Some(v)) => json!(scaled(
            v,
            policy.browser_memory_fraction,
            MIN_BROWSER_MEMORY_MB
        )),
        ("memory.auto_consolidate", _) if !policy.background_consolidation => json!(false),
        _ => raw.clone(),
    }
}

/// How generations are paced at a level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InferencePacing {
    pub delay_ms: i64,
    pub max_response_fraction: f64,
}

impl InferencePacing {
    pub const NONE: InferencePacing = InferencePacing {
        delay_ms: 0,
        max_response_fraction: 1.0,
    };

    pub fn of(policy: &GovernorPolicy) -> Self {
        Self {
            delay_ms: policy.inference_delay_ms,
            max_response_fraction: policy.max_response_fraction,
        }
    }

    /// The token limit of one reply: at most `max_tokens`, at least [`MIN_RESPONSE_TOKENS`] (or
    /// `max_tokens` itself when that is smaller).
    pub fn max_tokens(&self, max_tokens: i64) -> i64 {
        scaled(max_tokens, self.max_response_fraction, MIN_RESPONSE_TOKENS.min(max_tokens))
    }
}

// --------------------------------------------------------------------------- state (wire)

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorTransition {
    pub from: PressureLevel,
    pub to: PressureLevel,
    pub at: Timestamp,
    /// The signals of the sample that completed the change.
    pub reasons: Vec<String>,
}

/// A level change being counted toward (hysteresis).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorPending {
    pub toward: PressureLevel,
    pub samples: u32,
    pub needed: u32,
}

/// The governor as `resources.snapshot` reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernorState {
    /// `resources.adaptive_throttling`. Off: nothing is sampled and the level is NOMINAL.
    pub enabled: bool,
    /// The level in force.
    pub level: PressureLevel,
    /// When the level in force began.
    pub since: Timestamp,
    pub last_transition: Option<GovernorTransition>,
    /// The level the latest sample asked for, and why.
    pub sampled_level: Option<PressureLevel>,
    pub reasons: Vec<String>,
    pub signals: Option<PressureSample>,
    pub sampled_at: Option<Timestamp>,
    pub pending: Option<GovernorPending>,
    /// `native` (LAINativeHelper), `recorded` (a replayed trace) or `none`.
    pub source: String,
    pub sample_interval_ms: i64,
    pub samples: i64,
    pub failed_samples: i64,
    pub last_error: Option<String>,
    /// The helper process sampling for the governor, if one runs.
    pub helper_pid: Option<i64>,
    pub policy: GovernorPolicy,
}

/// Where samples come from.
#[async_trait]
pub trait PressureSource: Send + Sync {
    /// `native`, `recorded`, ...
    fn name(&self) -> &str;
    async fn sample(&self) -> LaiResult<PressureSample>;
    /// The process doing the sampling, if any.
    async fn running_pid(&self) -> Option<i64> {
        None
    }
    /// Release whatever sampling holds (a helper process).
    async fn stop(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use PressureLevel::*;

    fn sample(f: impl FnOnce(&mut PressureSample)) -> PressureSample {
        let mut s = PressureSample::calm();
        f(&mut s);
        s
    }

    #[test]
    fn policy_table_is_in_level_order() {
        for (i, level) in PressureLevel::ALL.iter().enumerate() {
            assert_eq!(POLICY_TABLE[i].level, *level);
            assert_eq!(policy_for(*level).level, *level);
        }
    }

    #[test]
    fn classify_takes_the_worst_signal() {
        assert_eq!(classify(&PressureSample::calm()), (Nominal, vec![]));
        let (l, r) = classify(&sample(|s| s.thermal_state = ThermalState::Fair));
        assert_eq!((l, r), (Reduced, vec!["thermal=fair".to_string()]));
        let (l, _) = classify(&sample(|s| s.memory_pressure = MemoryPressure::Warning));
        assert_eq!(l, Constrained);
        let (l, r) = classify(&sample(|s| {
            s.memory_pressure = MemoryPressure::Warning;
            s.thermal_state = ThermalState::Critical;
        }));
        assert_eq!((l, r), (Critical, vec!["thermal=critical".to_string()]));
        let (l, _) = classify(&sample(|s| s.memory_available_bytes = s.memory_total_bytes / 25));
        assert_eq!(l, Critical);
        let (l, _) = classify(&sample(|s| s.cpu_load = 2.0));
        assert_eq!(l, Constrained);
        let (l, _) = classify(&sample(|s| {
            s.power_source = PowerSource::Battery;
            s.battery_percent = Some(80);
        }));
        assert_eq!(l, Reduced);
        let (l, _) = classify(&sample(|s| {
            s.power_source = PowerSource::Battery;
            s.battery_percent = Some(4);
        }));
        assert_eq!(l, Critical);
        let (l, _) = classify(&sample(|s| s.low_power_mode = true));
        assert_eq!(l, Reduced);
    }

    #[test]
    fn escalates_after_three_and_deescalates_after_five() {
        let mut h = Hysteresis::default();
        assert_eq!(h.observe(Constrained), None);
        assert_eq!(h.observe(Critical), None);
        assert_eq!(h.pending(), Some((Constrained, 2, 3)));
        // the lowest of the three wins
        assert_eq!(h.observe(Critical), Some((Nominal, Constrained)));
        for _ in 0..4 {
            assert_eq!(h.observe(Nominal), None);
        }
        assert_eq!(h.pending(), Some((Nominal, 4, 5)));
        assert_eq!(h.observe(Reduced), Some((Constrained, Reduced)));
    }

    #[test]
    fn a_sample_at_the_level_or_across_it_restarts_the_count() {
        let mut h = Hysteresis::new(Reduced);
        h.observe(Critical);
        h.observe(Critical);
        h.observe(Reduced);
        assert_eq!(h.pending(), None);
        h.observe(Critical);
        h.observe(Critical);
        h.observe(Nominal); // across: the upward count is gone, a downward one starts
        assert_eq!(h.pending(), Some((Nominal, 1, 5)));
        assert_eq!(h.observe(Critical), None);
        assert_eq!(h.pending(), Some((Critical, 1, 3)));
        assert_eq!(h.level(), Reduced);
    }

    #[test]
    fn governed_values_never_exceed_the_users_settings() {
        let cases: &[(&str, &[i64])] = &[
            ("memory.context_token_budget", &[4_000, 5_000, 32_000, 100_000]),
            ("scheduler.max_concurrent_tasks", &[1, 2, 3, 4]),
            ("screen.capture_interval_seconds", &[0, 1, 30, 1_000, 3_600]),
            ("browser.max_sessions", &[1, 3, 8]),
            ("browser.memory_limit_mb", &[256, 300, 2048, 8192]),
            ("resources.model_memory_budget_bytes", &[1_000_000_000, 15_000_000_000]),
            ("inference.max_response_length", &[1, 1024]),
        ];
        for policy in &POLICY_TABLE {
            for (key, values) in cases {
                for v in *values {
                    let got = governed_setting(policy, key, &json!(v)).as_i64().unwrap();
                    if *key == "screen.capture_interval_seconds" {
                        // a longer interval is less work; 0 = periodic capture paused
                        assert!(got == 0 || got >= *v, "{key}={v} at {:?} -> {got}", policy.level);
                    } else {
                        assert!(got <= *v, "{key}={v} at {:?} -> {got}", policy.level);
                        assert!(got >= 1, "{key}");
                    }
                }
            }
            // the model budget is never touched: the 15 GB cap stays the ceiling
            assert_eq!(
                governed_setting(policy, "resources.model_memory_budget_bytes", &json!(15_000_000_000_i64)),
                json!(15_000_000_000_i64)
            );
            assert_ne!(
                governed_setting(policy, "memory.auto_consolidate", &json!(false)),
                json!(true)
            );
            let pacing = InferencePacing::of(policy);
            for max in [1, 8, 16, 100, 32_768] {
                let t = pacing.max_tokens(max);
                assert!(t <= max && t >= 1, "{max} -> {t}");
            }
        }
    }

    #[test]
    fn intervals_grow_and_critical_pauses_periodic_capture() {
        let key = "screen.capture_interval_seconds";
        assert_eq!(governed_setting(policy_for(Reduced), key, &json!(30)), json!(60));
        assert_eq!(governed_setting(policy_for(Constrained), key, &json!(30)), json!(120));
        assert_eq!(governed_setting(policy_for(Constrained), key, &json!(3000)), json!(3600));
        assert_eq!(governed_setting(policy_for(Critical), key, &json!(30)), json!(0));
        assert_eq!(governed_setting(policy_for(Critical), key, &json!(0)), json!(0));
    }

    #[test]
    fn levels_only_tighten() {
        for pair in POLICY_TABLE.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(b.inference_delay_ms >= a.inference_delay_ms);
            assert!(b.max_response_fraction <= a.max_response_fraction);
            assert!(b.context_budget_fraction <= a.context_budget_fraction);
            assert!(b.scheduler_max_concurrent <= a.scheduler_max_concurrent);
            assert!(b.browser_max_sessions <= a.browser_max_sessions);
            assert!(b.browser_memory_fraction <= a.browser_memory_fraction);
            assert!(a.background_consolidation || !b.background_consolidation);
        }
    }
}
