//! The Resource Governor with the real Swift helper (`LAINativeHelper`, `system.pressure`) and the
//! real core: live readings of this Mac decode as `PressureSample`s, are classified as the
//! contracts say, and the helper process starts on use and stops when throttling is turned off.
//!
//! Needs the helper built (`swift build` in `apps/macos`); skipped (with a note) when it is not.
//! What pressure the Mac is under is not controlled here — simulated load is `e2e_governor.rs`.

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::*;
use lai_contracts::components::governor::{classify, PressureSample};

fn built_helper() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../apps/macos/.build");
    [
        "debug",
        "release",
        "arm64-apple-macosx/debug",
        "arm64-apple-macosx/release",
    ]
    .iter()
    .map(|d| root.join(d).join("LAINativeHelper"))
    .find(|p| p.is_file())
}

#[tokio::test(flavor = "multi_thread")]
async fn governor_reads_this_mac_through_the_real_helper() {
    let Some(helper) = built_helper() else {
        eprintln!("LAINativeHelper is not built (swift build in apps/macos): skipped");
        return;
    };
    let tmp = short_tmp();
    std::env::set_var("LAI_NATIVE_HELPER", &helper);
    let app = start(make_settings(
        tmp.path(),
        json!({"governor": {"source": "native", "sample_interval_ms": 50}}),
    ))
    .await;
    let client = connect(&app, "LocalAIAssistant").await;

    let deadline = Instant::now() + Duration::from_secs(60);
    let g = loop {
        let g = ok(&client, "resources.snapshot", json!({})).await["snapshot"]["governor"].clone();
        if g["samples"].as_i64().unwrap_or(0) >= 3 {
            break g;
        }
        assert!(Instant::now() < deadline, "no samples from the helper: {g}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(g["source"], "native");
    assert_eq!(g["failed_samples"], 0, "{g}");
    let pid = g["helper_pid"].as_i64().expect("helper running");
    assert!(pid_alive(pid));

    let sample: PressureSample = serde_json::from_value(g["signals"].clone()).unwrap();
    assert!(sample.memory_total_bytes > 1_000_000_000, "{sample:?}");
    assert!(sample.memory_available_bytes > 0);
    assert!(sample.memory_available_bytes <= sample.memory_total_bytes);
    assert!(sample.cpu_load >= 0.0);
    if let Some(p) = sample.battery_percent {
        assert!((0..=100).contains(&p));
    }
    let (level, reasons) = classify(&sample);
    assert_eq!(g["sampled_level"], json!(level.as_str()));
    assert_eq!(g["reasons"], json!(reasons));
    eprintln!(
        "this Mac: {sample:?} -> {level} {reasons:?}; level in force {}",
        g["level"]
    );

    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.adaptive_throttling": false}}),
    )
    .await;
    wait_for(|| async move { !pid_alive(pid) }).await;
    let g = ok(&client, "resources.snapshot", json!({})).await["snapshot"]["governor"].clone();
    assert_eq!(g["level"], "nominal");
    assert_eq!(g["helper_pid"], Value::Null);
    app.stop().await.unwrap();
}
