//! The helper host against a scripted fake helper (`tests/fake_helper.py`): protocol, errors,
//! and that stopping leaves no helper process (nor anything it started) behind.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lai_contracts::components::screen::{
    HelperCaptureRequest, NativePermission, ScreenCaptureOutcome, ScreenHelper,
    ScreenHelperLauncher,
};
use lai_contracts::errors::ErrorCode;
use lai_infra_screen::{HelperCommand, SubprocessHelperLauncher, SubprocessScreenHelper};
use serde_json::{json, Value};

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_helper.py")
}

struct Fixture {
    dir: tempfile::TempDir,
    command: HelperCommand,
}

impl Fixture {
    /// The fake reads `LAI_FAKE_HELPER_*` from its environment: pass them as interpreter
    /// arguments instead (tests run in parallel and must not share process env).
    fn new(script: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("script.json");
        std::fs::write(&script_path, script.to_string()).unwrap();
        let log = dir.path().join("ops.log");
        let command = HelperCommand::new("/usr/bin/env")
            .arg(format!("LAI_FAKE_HELPER_SCRIPT={}", script_path.display()))
            .arg(format!("LAI_FAKE_HELPER_LOG={}", log.display()))
            .arg("python3")
            .arg(fake());
        Self { dir, command }
    }

    fn ops(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("ops.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn pids(&self, prefix: &str) -> Vec<i64> {
        self.ops()
            .iter()
            .filter_map(|l| l.strip_prefix(prefix)?.trim().parse().ok())
            .collect()
    }
}

fn alive(pid: i64) -> bool {
    // A zombie still answers kill(0); ask ps for the state instead.
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

async fn eventually_dead(pid: i64) -> bool {
    for _ in 0..50 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn request(previous: Option<&str>) -> HelperCaptureRequest {
    HelperCaptureRequest {
        excluded_bundle_ids: vec!["com.apple.Passwords".into()],
        redact_secure_fields: true,
        extract_text: true,
        previous_hash: previous.map(str::to_string),
        unchanged_distance: 4,
        max_text_chars: 20_000,
    }
}

#[tokio::test]
async fn speaks_the_protocol() {
    let f = Fixture::new(json!({
        "permissions": {"screen_recording": false, "accessibility": true},
        "frames": [
            {"hash": "00000000000000ff", "text": "Inbox (3)"},
            {"hash": "00000000000000fe", "text": "Inbox (3)"},
            {"frontmost": {"bundle_id": "com.apple.Passwords", "name": "Passwords"},
             "hash": "ffff000000000000", "text": "secret"},
        ],
    }));
    let helper = SubprocessScreenHelper::start(&f.command, None)
        .await
        .unwrap();
    assert!(helper.is_running());
    let pid = helper.pid().unwrap();
    assert!(alive(pid));

    let p = helper.permissions().await.unwrap();
    assert!(!p.screen_recording && p.accessibility);
    let err = helper.capture(request(None)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert!(helper
        .request_permission(NativePermission::ScreenRecording)
        .await
        .unwrap());
    assert!(helper.permissions().await.unwrap().screen_recording);

    let front = helper.frontmost().await.unwrap();
    assert_eq!(front.bundle_id.as_deref(), Some("com.apple.Safari"));

    let first = helper.capture(request(None)).await.unwrap();
    assert_eq!(first.outcome, ScreenCaptureOutcome::Captured);
    assert_eq!(first.text.as_deref(), Some("Inbox (3)"));
    assert_eq!(first.perceptual_hash.as_deref(), Some("00000000000000ff"));
    let second = helper
        .capture(request(Some("00000000000000ff")))
        .await
        .unwrap();
    assert_eq!(second.outcome, ScreenCaptureOutcome::Unchanged);
    assert_eq!(second.text, None);
    let third = helper
        .capture(request(Some("00000000000000ff")))
        .await
        .unwrap();
    assert_eq!(third.outcome, ScreenCaptureOutcome::Excluded);
    assert_eq!(third.text, None);

    helper.stop().await;
    assert!(!helper.is_running());
    assert!(eventually_dead(pid).await);
    assert!(f.ops().contains(&"shutdown".to_string()));
    let err = helper.frontmost().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InternalError);
}

#[tokio::test]
async fn stop_kills_a_helper_that_ignores_shutdown_and_its_children() {
    let f = Fixture::new(json!({"ignore_shutdown": true, "linger": true, "spawn_child": true}));
    let helper = SubprocessScreenHelper::start(&f.command, None)
        .await
        .unwrap();
    let pid = helper.pid().unwrap();
    let child = f.pids("child ")[0];
    assert!(alive(pid) && alive(child));
    let started = std::time::Instant::now();
    helper.stop().await;
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(eventually_dead(pid).await, "helper {pid} survived");
    assert!(
        eventually_dead(child).await,
        "helper child {child} survived"
    );
}

#[tokio::test]
async fn dropping_the_host_kills_the_helper() {
    let f = Fixture::new(json!({"linger": true, "spawn_child": true}));
    let helper = SubprocessScreenHelper::start(&f.command, None)
        .await
        .unwrap();
    let pid = helper.pid().unwrap();
    let child = f.pids("child ")[0];
    drop(helper);
    assert!(eventually_dead(pid).await);
    assert!(eventually_dead(child).await);
}

#[tokio::test]
async fn a_crash_fails_the_pending_call_and_marks_it_stopped() {
    let f = Fixture::new(json!({"crash_on": "capture"}));
    let helper = SubprocessScreenHelper::start(&f.command, None)
        .await
        .unwrap();
    let pid = helper.pid().unwrap();
    let err = helper.capture(request(None)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InternalError);
    assert!(eventually_dead(pid).await);
    for _ in 0..50 {
        if !helper.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!helper.is_running());
    helper.stop().await;
}

#[tokio::test]
async fn wrong_protocol_version_is_refused_and_nothing_is_left() {
    let f = Fixture::new(json!({"protocol": 2}));
    let err = SubprocessScreenHelper::start(&f.command, None)
        .await
        .err()
        .expect("refused");
    assert_eq!(err.code, ErrorCode::InternalError);
    let pid = f.pids("pid ")[0];
    assert!(eventually_dead(pid).await);
}

#[tokio::test]
async fn launcher_without_a_helper_reports_not_found() {
    let launcher = SubprocessHelperLauncher::new(None, None);
    assert_eq!(launcher.executable(), None);
    let err = launcher.launch().await.err().expect("no helper");
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn the_launcher_finds_a_helper_that_appears_after_the_core_started() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let f = Fixture::new(json!({}));
    let available = Arc::new(AtomicBool::new(false));
    let flag = available.clone();
    let command = f.command.clone();
    let launcher = SubprocessHelperLauncher::with_resolver(
        Arc::new(move || flag.load(Ordering::SeqCst).then(|| command.clone())),
        None,
    );
    // Not built yet: unavailable, not a panic or a stale cached path.
    assert_eq!(launcher.executable(), None);
    assert_eq!(
        launcher.launch().await.err().unwrap().code,
        ErrorCode::NotFound
    );
    // The helper appears while the core is running: the next check/launch finds it.
    available.store(true, Ordering::SeqCst);
    assert!(launcher.executable().is_some());
    let helper = launcher.launch().await.unwrap();
    assert!(helper.is_running());
    helper.stop().await;
}

#[tokio::test]
async fn launcher_writes_helper_stderr_to_a_private_log() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let f = Fixture::new(json!({}));
    let log = f.dir.path().join("helper.log");
    // An existing log created wider (e.g. by an older version) is tightened to 0600 on open.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o644)
        .open(&log)
        .unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    let launcher = SubprocessHelperLauncher::new(Some(f.command.clone()), Some(log.clone()));
    assert!(launcher.executable().unwrap().ends_with("env"));
    let helper = launcher.launch().await.unwrap();
    assert!(helper.is_running());
    helper.stop().await;
    let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "existing helper log is tightened to 0600");
}

mod keychain {
    use super::*;
    use lai_contracts::components::accounts::{Secret, SecretStore};
    use lai_infra_screen::NativeKeychain;

    const SERVICE_A: &str = "com.localaiassistant.accounts.11111111-1111-4111-8111-111111111111";
    const SERVICE_B: &str = "com.localaiassistant.accounts.22222222-2222-4222-8222-222222222222";

    fn keychain_fixture(idle: Duration) -> (Fixture, NativeKeychain, PathBuf) {
        let fixture = Fixture::new(json!({}));
        let store = fixture.dir.path().join("keychain.json");
        let command = HelperCommand::new("/usr/bin/env")
            .arg(format!("LAI_FAKE_HELPER_KEYCHAIN={}", store.display()))
            .arg(format!(
                "LAI_FAKE_HELPER_LOG={}",
                fixture.dir.path().join("ops.log").display()
            ))
            .arg("python3")
            .arg(fake());
        let keychain = NativeKeychain::with_idle(Some(command), None, idle);
        (fixture, keychain, store)
    }

    #[tokio::test]
    async fn items_are_kept_per_account_and_deleted_by_service() {
        let (fixture, keychain, store) = keychain_fixture(Duration::from_secs(30));
        keychain
            .put(SERVICE_A, "refresh_token", &Secret::new("1//token-a"))
            .await
            .unwrap();
        keychain
            .put(SERVICE_B, "refresh_token", &Secret::new("1//token-b"))
            .await
            .unwrap();
        let a = keychain.get(SERVICE_A, "refresh_token").await.unwrap();
        assert_eq!(a.unwrap().expose(), "1//token-a");
        assert_eq!(keychain.delete_service(SERVICE_A).await.unwrap(), 1);
        assert!(keychain
            .get(SERVICE_A, "refresh_token")
            .await
            .unwrap()
            .is_none());
        // The other account is untouched.
        let b = keychain.get(SERVICE_B, "refresh_token").await.unwrap();
        assert_eq!(b.unwrap().expose(), "1//token-b");
        // Nothing secret in the helper's log.
        let log = fixture.ops().join("\n");
        assert!(!log.contains("token-"), "{log}");
        assert!(std::fs::read_to_string(store).unwrap().contains("token-b"));
        keychain.stop().await;
    }

    #[tokio::test]
    async fn foreign_services_are_refused_before_and_inside_the_helper() {
        let (fixture, keychain, _) = keychain_fixture(Duration::from_secs(30));
        let err = keychain
            .get("com.apple.account.Google", "refresh_token")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        // Refused on our side: no helper was even started.
        assert!(keychain.running_pid().await.is_none());
        assert!(fixture.ops().is_empty());

        // The helper refuses on its own too (a host bug must not reach other items).
        let helper = SubprocessScreenHelper::start(&fixture.command, None)
            .await
            .unwrap();
        for (op, service) in [
            ("keychain_get", "com.apple.account.Google"),
            ("keychain_delete", "com.localaiassistant.accounts."),
            ("keychain_set", "login"),
        ] {
            let err = helper
                .raw_request(
                    op,
                    json!({"service": service, "account": "refresh_token", "secret": "x"}),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::PermissionDenied, "{op} {service}");
        }
        helper.stop().await;
    }

    #[tokio::test]
    async fn an_idle_timer_from_an_earlier_call_does_not_stop_a_call_in_flight() {
        // Each keychain call takes 250 ms while the idle timeout is 100 ms: the timer armed by
        // the first call fires while the second is still running and must not stop its helper
        // (P6-L1: generation is bumped when a call starts, not when it ends).
        let fixture = Fixture::new(json!({"keychain_delay_ms": 250}));
        let store = fixture.dir.path().join("keychain.json");
        let command = HelperCommand::new("/usr/bin/env")
            .arg(format!("LAI_FAKE_HELPER_KEYCHAIN={}", store.display()))
            .arg(format!(
                "LAI_FAKE_HELPER_SCRIPT={}",
                fixture.dir.path().join("script.json").display()
            ))
            .arg(format!(
                "LAI_FAKE_HELPER_LOG={}",
                fixture.dir.path().join("ops.log").display()
            ))
            .arg("python3")
            .arg(fake());
        let keychain = NativeKeychain::with_idle(Some(command), None, Duration::from_millis(100));
        keychain
            .put(SERVICE_A, "refresh_token", &Secret::new("1//first"))
            .await
            .unwrap();
        let pid = keychain.running_pid().await.expect("helper runs");
        // Start a second call before the first call's 100 ms idle timer fires; this call runs
        // for 250 ms, so that timer fires while it is in flight.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = keychain
            .put(SERVICE_B, "refresh_token", &Secret::new("1//second"))
            .await;
        assert!(
            second.is_ok(),
            "in-flight call was not interrupted: {second:?}"
        );
        assert_eq!(keychain.running_pid().await, Some(pid));
        let got = keychain.get(SERVICE_B, "refresh_token").await.unwrap();
        assert_eq!(got.unwrap().expose(), "1//second");
        keychain.stop().await;
    }

    #[tokio::test]
    async fn the_keychain_helper_stops_when_idle() {
        let (_fixture, keychain, _) = keychain_fixture(Duration::from_millis(300));
        keychain
            .put(SERVICE_A, "refresh_token", &Secret::new("1//x"))
            .await
            .unwrap();
        let pid = keychain.running_pid().await.expect("helper runs");
        assert!(alive(pid));
        assert!(eventually_dead(pid).await, "idle helper still running");
        assert!(keychain.running_pid().await.is_none());
        // It starts again on the next use and the item is still there.
        let again = keychain.get(SERVICE_A, "refresh_token").await.unwrap();
        assert_eq!(again.unwrap().expose(), "1//x");
        keychain.stop().await;
    }
}

mod automation {
    use super::*;
    use lai_contracts::components::automation::AutomationBackend;
    use lai_infra_screen::NativeAutomation;

    fn auto_fixture(script: Value, idle: Duration) -> (Fixture, NativeAutomation) {
        let f = Fixture::new(script);
        let calls = f.dir.path().join("calls.jsonl");
        let command = HelperCommand::new("/usr/bin/env")
            .arg(format!(
                "LAI_FAKE_HELPER_SCRIPT={}",
                f.dir.path().join("script.json").display()
            ))
            .arg(format!(
                "LAI_FAKE_HELPER_LOG={}",
                f.dir.path().join("ops.log").display()
            ))
            .arg(format!("LAI_FAKE_HELPER_CALLS={}", calls.display()))
            .arg("python3")
            .arg(fake());
        let auto = NativeAutomation::with_idle(Some(command), None, idle);
        (f, auto)
    }

    #[tokio::test]
    async fn speaks_the_automation_protocol() {
        let (f, auto) = auto_fixture(
            json!({
                "idle_seconds": [0.4, 3.5],
                "automation_permissions": {"accessibility": false, "automation_targets": []},
            }),
            Duration::from_secs(30),
        );
        assert!(auto.executable().is_some());
        assert!(auto.running_pid().await.is_none());
        assert_eq!(auto.idle_seconds().await.unwrap(), 0.4);
        assert_eq!(auto.idle_seconds().await.unwrap(), 3.5);
        let p = auto.permissions().await.unwrap();
        assert!(!p.accessibility && p.automation_targets.is_empty());
        let p = auto.request_permission("accessibility").await.unwrap();
        assert!(p.accessibility);
        let p = auto.request_permission("com.apple.Notes").await.unwrap();
        assert_eq!(p.automation_targets, vec!["com.apple.Notes"]);
        let apps = auto.list_apps().await.unwrap();
        assert!(apps.iter().any(|a| a.bundle_id == "com.apple.Notes"));
        let shortcuts = auto.list_shortcuts().await.unwrap();
        assert_eq!(shortcuts[0].name, "텍스트를 알림으로");

        let opened = auto.open_app("com.apple.Notes").await.unwrap();
        assert_eq!(opened["opened"], true);
        assert_eq!(opened["activated"], false);
        let note = auto.create_note("제목", "본문").await.unwrap();
        assert_eq!(note["title"], "제목");
        let ran = auto
            .run_shortcut("집중 모드", Some("입력"), 12.5)
            .await
            .unwrap();
        assert_eq!(ran["ran"], true);
        // The run's own limit reaches the helper (clamped to 1..=55 s).
        assert_eq!(ran["timeout_seconds"], 12.5);
        let ran = auto.run_shortcut("집중 모드", None, 500.0).await.unwrap();
        assert_eq!(ran["input_chars"], 0);
        assert_eq!(ran["timeout_seconds"], 55.0);
        // unknown apps and shortcuts are refused by the helper
        assert_eq!(
            auto.open_app("com.example.Missing").await.unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(
            auto.run_shortcut("없는 단축키", None, 30.0)
                .await
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        // The exact arguments reached the helper (an argv item / JSON string, never a shell).
        let calls = std::fs::read_to_string(f.dir.path().join("calls.jsonl")).unwrap();
        assert!(
            calls.contains("\"op\": \"automation.create_note\""),
            "{calls}"
        );
        assert!(calls.contains("제목") && calls.contains("본문"), "{calls}");
        assert!(calls.contains("\"activate\": false"), "{calls}");

        let pid = auto.running_pid().await.expect("helper runs");
        assert!(alive(pid));
        auto.stop().await;
        assert!(eventually_dead(pid).await);
        assert!(auto.running_pid().await.is_none());
    }

    #[tokio::test]
    async fn helper_errors_are_mapped_and_a_missing_helper_is_unavailable() {
        let (_f, auto) = auto_fixture(
            json!({
                "error_on": {
                    "automation.create_note": {"code": "permission_denied", "message": "Automation is not allowed"},
                    "automation.run_shortcut": {"code": "unavailable", "message": "Shortcuts is not available"}
                }
            }),
            Duration::from_secs(30),
        );
        let err = auto.create_note("x", "y").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        let err = auto
            .run_shortcut("집중 모드", None, 30.0)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AutomationUnavailable);
        auto.stop().await;

        let none = NativeAutomation::new(None, None);
        assert_eq!(none.executable(), None);
        assert_eq!(
            none.idle_seconds().await.unwrap_err().code,
            ErrorCode::AutomationUnavailable
        );
        assert!(none.running_pid().await.is_none());
    }

    #[tokio::test]
    async fn the_automation_helper_stops_when_idle() {
        let (_f, auto) = auto_fixture(json!({}), Duration::from_millis(300));
        assert_eq!(auto.idle_seconds().await.unwrap(), 10.0);
        let pid = auto.running_pid().await.expect("helper runs");
        assert!(alive(pid));
        assert!(eventually_dead(pid).await, "idle helper still running");
        assert!(auto.running_pid().await.is_none());
        // It starts again on the next use.
        assert_eq!(auto.idle_seconds().await.unwrap(), 10.0);
        auto.stop().await;
    }
}

/// Open descriptor numbers of `pid` (Linux `/proc`, macOS `lsof`).
fn fds_of(pid: i64) -> Vec<i64> {
    if cfg!(target_os = "linux") {
        return std::fs::read_dir(format!("/proc/{pid}/fd"))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
    }
    let out = std::process::Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "0-65535", "-F", "f"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix('f')?.parse().ok())
        .collect()
}

#[tokio::test]
async fn the_helper_inherits_no_stray_descriptor() {
    use lai_contracts::components::screen::ScreenHelper;
    // A descriptor an ancestor left open without close-on-exec (a terminal, launchd, a CI runner).
    // SAFETY: duplicating our own stderr; closed again below.
    let stray = unsafe { libc::fcntl(2, libc::F_DUPFD, 300) };
    assert!(stray >= 300, "fcntl gave {stray}");
    let f = Fixture::new(json!({}));
    let helper = SubprocessScreenHelper::start(&f.command, None)
        .await
        .unwrap();
    // SAFETY: closing the descriptor duplicated above.
    unsafe { libc::close(stray) };
    let pid = helper.pid().unwrap();
    let fds = fds_of(pid);
    assert!(!fds.is_empty(), "could not list the helper's descriptors");
    assert!(
        !fds.contains(&i64::from(stray)),
        "helper inherited fd {stray}: {fds:?}"
    );
    helper.stop().await;
}
