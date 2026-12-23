//! Resource Governor (Phase 8): every level transition, the 3/5 hysteresis, failed samples, the
//! `resources.adaptive_throttling` switch, listeners, audit, and the governed values each consumer
//! reads — driven through the real `RecordedPressureSource` (a trace file of samples), so the same
//! code path as the core's sampling loop runs.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use lai_application::governor::{
    RecordedPressureSource, SystemGovernor, ENABLED_KEY, FAILED_SAMPLES_TO_RELAX, IDLE_INTERVALS,
};
use lai_contracts::components::governor::{
    policy_for, MemoryPressure, PowerSource, PressureLevel, PressureSample, PressureSource,
    ThermalState, DEESCALATE_AFTER, ESCALATE_AFTER, GOVERNED_KEYS,
};
use lai_contracts::lifecycle::Component;
use lai_contracts::JsonValue;

use common::MemAudit;

use PressureLevel::*;

const GB: i64 = 1024 * 1024 * 1024;

// ------------------------------------------------------------------ samples

fn calm() -> PressureSample {
    PressureSample::calm()
}

/// Memory load: `available` GB free out of 32.
fn memory(available_gb: f64) -> PressureSample {
    PressureSample {
        memory_available_bytes: (available_gb * GB as f64) as i64,
        ..calm()
    }
}

fn thermal(state: ThermalState) -> PressureSample {
    PressureSample {
        thermal_state: state,
        ..calm()
    }
}

fn level_of(level: PressureLevel) -> PressureSample {
    match level {
        Nominal => calm(),
        Reduced => memory(5.0), // 16 % free
        Constrained => thermal(ThermalState::Serious),
        Critical => PressureSample {
            memory_pressure: MemoryPressure::Critical,
            ..memory(1.0)
        },
    }
}

// ------------------------------------------------------------------ trace

struct Trace {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Trace {
    fn new(samples: &[PressureSample]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let t = Self { _dir: dir, path };
        t.write(samples);
        t
    }

    fn write(&self, samples: &[PressureSample]) {
        let mut text = String::from("# recorded pressure trace\n");
        for s in samples {
            text.push_str(&serde_json::to_string(s).unwrap());
            text.push('\n');
        }
        std::fs::write(&self.path, text).unwrap();
    }

    fn append(&self, samples: &[PressureSample]) {
        let mut text = std::fs::read_to_string(&self.path).unwrap();
        for s in samples {
            text.push_str(&serde_json::to_string(s).unwrap());
            text.push('\n');
        }
        std::fs::write(&self.path, text).unwrap();
    }
}

struct Rig {
    governor: SystemGovernor,
    source: Arc<RecordedPressureSource>,
    enabled: Arc<AtomicBool>,
    audit: Arc<MemAudit>,
    changes: Arc<Mutex<Vec<(PressureLevel, PressureLevel)>>>,
}

fn rig(path: &Path, interval: Duration) -> Rig {
    let source = Arc::new(RecordedPressureSource::new(path));
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = enabled.clone();
    let audit = Arc::new(MemAudit::default());
    let governor = SystemGovernor::new(
        Some(source.clone() as Arc<dyn PressureSource>),
        Arc::new(move || flag.load(Ordering::SeqCst)),
        interval,
        Some(audit.clone()),
    );
    let changes = Arc::new(Mutex::new(Vec::new()));
    let seen = changes.clone();
    governor.add_listener(Arc::new(move |from, to| {
        seen.lock().unwrap().push((from, to))
    }));
    Rig {
        governor,
        source,
        enabled,
        audit,
        changes,
    }
}

impl Rig {
    /// Sample `n` times; the levels in force after each sample.
    async fn step(&self, n: usize) -> Vec<PressureLevel> {
        let mut levels = Vec::new();
        for _ in 0..n {
            self.governor.sample_once().await.expect("sample");
            levels.push(self.governor.level());
        }
        levels
    }

    fn changes(&self) -> Vec<(PressureLevel, PressureLevel)> {
        self.changes.lock().unwrap().clone()
    }
}

fn repeat(sample: PressureSample, n: usize) -> Vec<PressureSample> {
    vec![sample; n]
}

const E: usize = ESCALATE_AFTER as usize;
const D: usize = DEESCALATE_AFTER as usize;

// ------------------------------------------------------------------ transitions

#[tokio::test]
async fn escalates_one_level_at_a_time_after_three_samples_each() {
    let mut trace = Vec::new();
    trace.extend(repeat(level_of(Reduced), E));
    trace.extend(repeat(level_of(Constrained), E));
    trace.extend(repeat(level_of(Critical), E));
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_secs(1));

    let levels = r.step(3 * E).await;
    assert_eq!(
        levels,
        vec![
            Nominal,
            Nominal,
            Reduced,
            Reduced,
            Reduced,
            Constrained,
            Constrained,
            Constrained,
            Critical
        ]
    );
    assert_eq!(
        r.changes(),
        vec![
            (Nominal, Reduced),
            (Reduced, Constrained),
            (Constrained, Critical)
        ]
    );
}

#[tokio::test]
async fn de_escalates_after_five_samples_each() {
    let mut trace = repeat(level_of(Critical), E);
    trace.extend(repeat(level_of(Constrained), D));
    trace.extend(repeat(level_of(Reduced), D));
    trace.extend(repeat(calm(), D));
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_secs(1));

    assert_eq!(r.step(E).await.last(), Some(&Critical));
    let down = r.step(3 * D).await;
    assert_eq!(&down[..D - 1], &vec![Critical; D - 1][..]);
    assert_eq!(down[D - 1], Constrained);
    assert_eq!(down[2 * D - 1], Reduced);
    assert_eq!(down[3 * D - 1], Nominal);
    assert_eq!(
        r.changes(),
        vec![
            (Nominal, Critical),
            (Critical, Constrained),
            (Constrained, Reduced),
            (Reduced, Nominal)
        ]
    );
}

#[tokio::test]
async fn every_pair_of_levels_is_reachable_directly() {
    // A sustained jump goes straight to the sampled level, in both directions.
    let all = [Nominal, Reduced, Constrained, Critical];
    for &from in &all {
        for &to in &all {
            if from == to {
                continue;
            }
            let mut trace = repeat(level_of(from), if from == Nominal { 1 } else { E });
            let n = if to > from { E } else { D };
            trace.extend(repeat(level_of(to), n));
            let t = Trace::new(&trace);
            let r = rig(&t.path, Duration::from_secs(1));
            if from != Nominal {
                r.step(E).await;
            } else {
                r.step(1).await;
            }
            assert_eq!(r.governor.level(), from, "setup {from}");
            let levels = r.step(n).await;
            assert_eq!(&levels[..n - 1], &vec![from; n - 1][..], "{from} -> {to}");
            assert_eq!(levels[n - 1], to, "{from} -> {to}");
            let last = r
                .governor
                .state()
                .await
                .last_transition
                .expect("transition");
            assert_eq!((last.from, last.to), (from, to));
        }
    }
}

// ------------------------------------------------------------------ hysteresis

#[tokio::test]
async fn a_short_spike_does_not_escalate() {
    let mut trace = repeat(level_of(Critical), E - 1);
    trace.push(calm());
    trace.extend(repeat(level_of(Critical), E - 1));
    trace.push(calm());
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_secs(1));

    r.step(E - 1).await;
    let pending = r.governor.state().await.pending.expect("pending");
    assert_eq!(
        (pending.toward, pending.samples, pending.needed),
        (Critical, 2, 3)
    );
    assert_eq!(r.step(E + 1).await, vec![Nominal; E + 1]);
    assert!(r.changes().is_empty());
    assert!(r.governor.state().await.pending.is_none());
}

#[tokio::test]
async fn escalation_settles_on_the_mildest_of_the_three_samples() {
    let t = Trace::new(&[level_of(Critical), level_of(Reduced), level_of(Critical)]);
    let r = rig(&t.path, Duration::from_secs(1));
    assert_eq!(r.step(E).await.last(), Some(&Reduced));
}

#[tokio::test]
async fn recovery_settles_on_the_worst_of_the_five_samples_and_a_relapse_restarts_it() {
    let mut trace = repeat(level_of(Critical), E);
    // Four calm samples, then one at the current level: the count starts over.
    trace.extend(repeat(calm(), D - 1));
    trace.push(level_of(Critical));
    // Five below: calm, calm, CONSTRAINED, calm, calm → the worst of them is CONSTRAINED.
    trace.extend([calm(), calm(), level_of(Constrained), calm(), calm()]);
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_secs(1));

    r.step(E).await;
    assert_eq!(r.step(D).await, vec![Critical; D]);
    assert!(r.governor.state().await.pending.is_none());
    assert_eq!(r.step(D).await.last(), Some(&Constrained));
}

// ------------------------------------------------------------------ signals

#[tokio::test]
async fn each_signal_drives_its_level() {
    let cases: Vec<(PressureSample, PressureLevel, &str)> = vec![
        (memory(5.0), Reduced, "memory_available=16%"),
        (memory(2.5), Constrained, "memory_available=8%"),
        (memory(1.0), Critical, "memory_available=3%"),
        (
            PressureSample {
                memory_pressure: MemoryPressure::Warning,
                ..calm()
            },
            Constrained,
            "memory_pressure=warning",
        ),
        (thermal(ThermalState::Fair), Reduced, "thermal=fair"),
        (
            thermal(ThermalState::Serious),
            Constrained,
            "thermal=serious",
        ),
        (
            thermal(ThermalState::Critical),
            Critical,
            "thermal=critical",
        ),
        (
            PressureSample {
                cpu_load: 0.9,
                ..calm()
            },
            Reduced,
            "cpu_load=0.90",
        ),
        (
            PressureSample {
                cpu_load: 2.0,
                ..calm()
            },
            Constrained,
            "cpu_load=2.00",
        ),
        (
            PressureSample {
                power_source: PowerSource::Battery,
                battery_percent: Some(80),
                ..calm()
            },
            Reduced,
            "on_battery",
        ),
        (
            PressureSample {
                power_source: PowerSource::Battery,
                battery_percent: Some(15),
                ..calm()
            },
            Constrained,
            "battery=15%",
        ),
        (
            PressureSample {
                power_source: PowerSource::Battery,
                battery_percent: Some(4),
                ..calm()
            },
            Critical,
            "battery=4%",
        ),
        (
            PressureSample {
                low_power_mode: true,
                ..calm()
            },
            Reduced,
            "low_power_mode",
        ),
    ];
    for (sample, level, reason) in cases {
        let t = Trace::new(std::slice::from_ref(&sample));
        let r = rig(&t.path, Duration::from_secs(1));
        r.step(E).await;
        let state = r.governor.state().await;
        assert_eq!(state.level, level, "{reason}");
        assert_eq!(state.sampled_level, Some(level), "{reason}");
        assert!(
            state.reasons.iter().any(|x| x == reason),
            "{reason}: {:?}",
            state.reasons
        );
        assert_eq!(state.signals, Some(sample));
        let last = state.last_transition.expect("transition");
        assert!(last.reasons.iter().any(|x| x == reason));
    }
}

// ------------------------------------------------------------------ trace replay

#[tokio::test]
async fn the_trace_repeats_its_last_sample_and_reads_appended_ones_next() {
    let t = Trace::new(&[calm()]);
    let r = rig(&t.path, Duration::from_secs(1));
    r.step(3).await;
    assert_eq!(r.governor.level(), Nominal);
    t.append(&repeat(thermal(ThermalState::Critical), E));
    assert_eq!(r.step(E).await.last(), Some(&Critical));
    // Replaced and rewound: the new trace plays from its start.
    t.write(&repeat(calm(), D));
    r.source.rewind();
    assert_eq!(r.step(D).await.last(), Some(&Nominal));
    assert_eq!(r.governor.state().await.samples, (3 + E + D) as i64);
}

#[tokio::test]
async fn a_failed_sample_counts_for_nothing() {
    let t = Trace::new(&repeat(level_of(Critical), E - 1));
    let r = rig(&t.path, Duration::from_secs(1));
    r.step(E - 1).await;

    std::fs::write(&t.path, "{not json}\n").unwrap();
    r.source.rewind();
    let err = r.governor.sample_once().await.unwrap_err();
    assert!(err.message.contains("invalid"), "{}", err.message);
    std::fs::remove_file(&t.path).unwrap();
    assert!(r.governor.sample_once().await.is_err());

    let state = r.governor.state().await;
    assert_eq!(state.level, Nominal);
    assert_eq!(state.failed_samples, 2);
    assert_eq!(state.samples, (E - 1) as i64);
    assert!(state.last_error.is_some());
    // The escalation in progress was not reset by the failures, nor advanced.
    assert_eq!(state.pending.map(|p| p.samples), Some((E - 1) as u32));
    let health = r.governor.check_health().await;
    assert!(health.healthy);

    // The next good sample completes it and clears the error.
    t.write(&[level_of(Critical)]);
    r.source.rewind();
    assert_eq!(r.step(1).await, vec![Critical]);
    assert!(r.governor.state().await.last_error.is_none());
}

// ------------------------------------------------------------------ adaptive_throttling switch

#[tokio::test]
async fn turning_throttling_off_drops_to_nominal_and_on_starts_over() {
    let t = Trace::new(&[level_of(Critical)]);
    let r = rig(&t.path, Duration::from_secs(1));
    r.step(E).await;
    assert_eq!(r.governor.level(), Critical);

    r.enabled.store(false, Ordering::SeqCst);
    // Unrelated keys change nothing.
    r.governor.settings_changed(&["screen.enabled".to_string()]);
    assert_eq!(r.changes().len(), 1);
    r.governor.settings_changed(&[ENABLED_KEY.to_string()]);
    assert_eq!(r.changes(), vec![(Nominal, Critical), (Critical, Nominal)]);

    let state = r.governor.state().await;
    assert!(!state.enabled);
    assert_eq!(state.level, Nominal);
    assert_eq!(state.policy, *policy_for(Nominal));
    let last = state.last_transition.unwrap();
    assert_eq!((last.from, last.to), (Critical, Nominal));
    assert_eq!(last.reasons, vec![format!("{ENABLED_KEY}=off")]);
    // Off: every governed value passes through.
    for key in GOVERNED_KEYS {
        assert_eq!(r.governor.governed(key, &json!(7)), json!(7), "{key}");
    }
    assert_eq!(
        r.governor.governed("memory.auto_consolidate", &json!(true)),
        json!(true)
    );
    let health = r.governor.check_health().await;
    assert_eq!(health.detail.as_deref(), Some("adaptive throttling off"));

    // On again: from NOMINAL, and the hysteresis counts afresh.
    r.enabled.store(true, Ordering::SeqCst);
    r.governor.settings_changed(&[ENABLED_KEY.to_string()]);
    assert_eq!(r.governor.level(), Nominal);
    assert_eq!(r.step(E).await, vec![Nominal, Nominal, Critical]);
}

// ------------------------------------------------------------------ audit

#[tokio::test]
async fn transitions_are_audited() {
    let mut trace = repeat(level_of(Constrained), E);
    trace.extend(repeat(calm(), D));
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_secs(1));
    r.step(E + D).await;
    let events = r.audit.of_type("resources.governor_level");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].details["from"], json!("nominal"));
    assert_eq!(events[0].details["to"], json!("constrained"));
    assert_eq!(events[0].details["reasons"], json!(["thermal=serious"]));
    assert_eq!(events[1].details["to"], json!("nominal"));
}

// ------------------------------------------------------------------ governed values

fn user_settings(key: &str) -> JsonValue {
    match key {
        "memory.context_token_budget" => json!(32_000),
        "memory.auto_consolidate" => json!(true),
        "scheduler.max_concurrent_tasks" => json!(4),
        "screen.capture_interval_seconds" => json!(60),
        "browser.max_sessions" => json!(4),
        "browser.memory_limit_mb" => json!(2048),
        "model.memory_budget_gb" => json!(15),
        _ => JsonValue::Null,
    }
}

#[tokio::test]
async fn each_consumer_sees_its_governed_value_at_each_level() {
    // (level, context, consolidate, scheduler, screen, browser sessions, browser MB, delay, tokens of 1000)
    let expected = [
        (Nominal, 32_000, true, 4, 60, 4, 2048, 0, 1000),
        (Reduced, 24_000, true, 2, 120, 2, 2048, 250, 1000),
        (Constrained, 16_000, false, 1, 240, 1, 1536, 1000, 500),
        (Critical, 8_000, false, 1, 0, 1, 1024, 3000, 250),
    ];
    for (level, context, consolidate, sched, screen, sessions, mb, delay, tokens) in expected {
        let t = Trace::new(&[level_of(level)]);
        let r = rig(&t.path, Duration::from_secs(1));
        r.step(E).await;
        assert_eq!(r.governor.level(), level);
        let read = r.governor.govern(user_settings);
        assert_eq!(
            read("memory.context_token_budget"),
            json!(context),
            "{level}"
        );
        assert_eq!(
            read("memory.auto_consolidate"),
            json!(consolidate),
            "{level}"
        );
        assert_eq!(
            read("scheduler.max_concurrent_tasks"),
            json!(sched),
            "{level}"
        );
        assert_eq!(
            read("screen.capture_interval_seconds"),
            json!(screen),
            "{level}"
        );
        assert_eq!(read("browser.max_sessions"), json!(sessions), "{level}");
        assert_eq!(read("browser.memory_limit_mb"), json!(mb), "{level}");
        // The model memory cap is not governed: 15 GB at every level.
        assert_eq!(read("model.memory_budget_gb"), json!(15), "{level}");
        let pacing = r.governor.pacing();
        assert_eq!(pacing.delay_ms, delay, "{level}");
        assert_eq!(pacing.max_tokens(1000), tokens, "{level}");
        assert_eq!(r.governor.state().await.policy, *policy_for(level));
    }
}

#[tokio::test]
async fn governed_values_never_ask_for_more_than_the_user_setting() {
    let small = |key: &str| match key {
        "memory.context_token_budget" => json!(3_000),
        "scheduler.max_concurrent_tasks" => json!(1),
        "screen.capture_interval_seconds" => json!(0),
        "browser.max_sessions" => json!(1),
        "browser.memory_limit_mb" => json!(200),
        "memory.auto_consolidate" => json!(false),
        _ => JsonValue::Null,
    };
    let t = Trace::new(&[level_of(Critical)]);
    let r = rig(&t.path, Duration::from_secs(1));
    r.step(E).await;
    let read = r.governor.govern(small);
    for key in GOVERNED_KEYS {
        assert_eq!(read(key), small(key), "{key} at CRITICAL");
    }
    assert_eq!(r.governor.pacing().max_tokens(8), 8);
}

// ------------------------------------------------------------------ the sampling loop

#[tokio::test]
async fn the_component_loop_samples_on_its_interval_and_stops() {
    let mut trace = repeat(calm(), 2);
    trace.extend(repeat(level_of(Constrained), E));
    let t = Trace::new(&trace);
    let r = rig(&t.path, Duration::from_millis(20));
    r.governor.start().await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while r.governor.level() != Constrained {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the loop did not escalate"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    r.governor.stop().await.unwrap();
    let after = r.governor.state().await.samples;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        r.governor.state().await.samples,
        after,
        "sampling went on after stop"
    );
    let state = r.governor.state().await;
    assert_eq!(state.source, "recorded");
    assert_eq!(state.sample_interval_ms, 20);
    assert!(state.helper_pid.is_none());
}

#[tokio::test(start_paused = true)]
async fn the_loop_rests_while_nothing_runs_and_wakes_for_work() {
    let every = Duration::from_secs(5);
    let t = Trace::new(&[calm()]);
    let r = rig(&t.path, every);
    let busy = Arc::new(AtomicBool::new(false));
    let flag = busy.clone();
    r.governor
        .set_busy_source(Arc::new(move || flag.load(Ordering::SeqCst)));
    // Not through `state()`: looking at it counts as interest.
    let samples_in = |time: Duration| {
        let source = r.source.clone();
        async move {
            let before = source.reads();
            tokio::time::sleep(time).await;
            source.reads() - before
        }
    };
    r.governor.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let minute = Duration::from_secs(60);
    assert_eq!(samples_in(minute).await, 12 / IDLE_INTERVALS as usize);
    // Work begins right after a sample: the next one does not wait for the long pause to end.
    busy.store(true, Ordering::SeqCst);
    r.governor.work_started();
    assert_eq!(samples_in(Duration::from_millis(500)).await, 1);
    assert_eq!(samples_in(minute).await, 12);
    // Nothing runs, but the Mac is under load: followed at the full rate.
    busy.store(false, Ordering::SeqCst);
    t.write(&[level_of(Constrained)]);
    r.source.rewind();
    tokio::time::sleep(every * IDLE_INTERVALS * 2).await;
    assert_eq!(r.governor.level(), Constrained);
    assert_eq!(samples_in(minute).await, 12);
    r.governor.stop().await.unwrap();
}

#[tokio::test]
async fn the_loop_samples_nothing_while_throttling_is_off() {
    let t = Trace::new(&[level_of(Critical)]);
    let r = rig(&t.path, Duration::from_millis(10));
    r.enabled.store(false, Ordering::SeqCst);
    r.governor.settings_changed(&[ENABLED_KEY.to_string()]);
    r.governor.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(r.governor.state().await.samples, 0);
    // Turned on: the loop wakes at once and starts sampling.
    r.enabled.store(true, Ordering::SeqCst);
    r.governor.settings_changed(&[ENABLED_KEY.to_string()]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while r.governor.level() != Critical {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    r.governor.stop().await.unwrap();
}

#[tokio::test]
async fn without_a_source_the_level_stays_nominal() {
    let g = SystemGovernor::new(None, Arc::new(|| true), Duration::from_millis(10), None);
    assert!(g.sample_once().await.unwrap().is_none());
    let state = g.state().await;
    assert_eq!(state.source, "none");
    assert_eq!(state.level, Nominal);
    assert_eq!(state.samples, 0);
}

#[tokio::test]
async fn a_source_that_keeps_failing_does_not_keep_the_old_level() {
    let t = Trace::new(&repeat(level_of(Critical), E));
    let r = rig(&t.path, Duration::from_secs(1));
    assert_eq!(r.step(E).await.last(), Some(&Critical));

    // The helper dies while CRITICAL: a few failures change nothing...
    std::fs::remove_file(&t.path).unwrap();
    for _ in 0..FAILED_SAMPLES_TO_RELAX - 1 {
        assert!(r.governor.sample_once().await.is_err());
    }
    assert_eq!(r.governor.level(), Critical);
    // ...but once the level has been unknown for that long, throttling stops.
    assert!(r.governor.sample_once().await.is_err());
    let state = r.governor.state().await;
    assert_eq!(state.level, Nominal);
    let last = state.last_transition.unwrap();
    assert_eq!((last.from, last.to), (Critical, Nominal));
    assert!(
        last.reasons[0].contains("failed in a row"),
        "{:?}",
        last.reasons
    );
    assert_eq!(r.changes().last(), Some(&(Critical, Nominal)));
    let audited = r.audit.of_type("resources.governor_level");
    assert_eq!(audited.last().unwrap().details["to"], "nominal");

    // Good samples again: the usual hysteresis from NOMINAL.
    t.write(&repeat(level_of(Critical), E));
    r.source.rewind();
    assert_eq!(r.step(E).await.last(), Some(&Critical));
}

// ------------------------------------------------------------------ GPU (Phase 8 extension)

#[tokio::test]
async fn the_gpu_total_counts_as_other_apps_only_while_no_inference_runs() {
    let busy_gpu = PressureSample {
        gpu_utilization: Some(0.95),
        ..calm()
    };
    let trace = Trace::new(&repeat(busy_gpu, 20));
    let r = rig(&trace.path, Duration::from_millis(10));
    // Unknown own activity: the total is never taken for other apps' use.
    assert_eq!(r.step(E).await, vec![PressureLevel::Nominal; E]);
    let generating = Arc::new(AtomicBool::new(true));
    let g = generating.clone();
    r.governor.set_own_activity(
        Arc::new(move || g.load(Ordering::SeqCst)),
        Arc::new(|| vec![4242]),
    );
    // While the assistant generates, its own GPU use is in the total: no signal.
    assert_eq!(r.step(E).await, vec![PressureLevel::Nominal; E]);
    assert_eq!(
        r.governor
            .state()
            .await
            .signals
            .unwrap()
            .gpu_other_utilization,
        None
    );
    // Idle: the busy GPU is other apps' -> the assistant yields.
    generating.store(false, Ordering::SeqCst);
    let levels = r.step(E).await;
    assert_eq!(levels.last(), Some(&PressureLevel::Constrained));
    let state = r.governor.state().await;
    assert_eq!(state.reasons, vec!["gpu_other=95%".to_string()]);
    assert_eq!(state.policy.token_pause_ms, 60);
}

#[tokio::test]
async fn a_helper_measured_share_of_other_apps_wins_over_the_total() {
    let sample = PressureSample {
        gpu_utilization: Some(0.95),
        gpu_other_utilization: Some(0.55),
        ..calm()
    };
    let trace = Trace::new(&repeat(sample, 10));
    let r = rig(&trace.path, Duration::from_millis(10));
    r.governor
        .set_own_activity(Arc::new(|| true), Arc::new(Vec::new));
    assert_eq!(r.step(E).await.last(), Some(&PressureLevel::Reduced));
    assert_eq!(
        r.governor.state().await.reasons,
        vec!["gpu_other=55%".to_string()]
    );
}
