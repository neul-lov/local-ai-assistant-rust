//! Port of tests/unit/test_lifecycle.py: LifecycleManager ordering, rollback and failure
//! aggregation, with small recording components.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use lai_application::lifecycle::LifecycleManager;
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, ComponentState, HealthCheck};

type Log = Arc<Mutex<Vec<String>>>;

struct Recorder {
    name: String,
    log: Log,
    fail_start: bool,
    fail_stop: bool,
}

fn recorder(name: &str, log: &Log) -> Arc<dyn Component> {
    Arc::new(Recorder {
        name: name.into(),
        log: log.clone(),
        fail_start: false,
        fail_stop: false,
    })
}

#[async_trait]
impl Component for Recorder {
    fn name(&self) -> &str {
        &self.name
    }
    async fn start(&self) -> LaiResult<()> {
        self.log
            .lock()
            .unwrap()
            .push(format!("start:{}", self.name));
        if self.fail_start {
            return Err(LaiError::storage("boom"));
        }
        Ok(())
    }
    async fn stop(&self) -> LaiResult<()> {
        self.log.lock().unwrap().push(format!("stop:{}", self.name));
        if self.fail_stop {
            // Python raised RuntimeError; a Rust component can only fail with a LaiError.
            return Err(LaiError::internal("stop failed"));
        }
        Ok(())
    }
    async fn check_health(&self) -> HealthCheck {
        HealthCheck {
            healthy: true,
            detail: Some(self.name.clone()),
        }
    }
}

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

#[tokio::test]
async fn ordered_start_and_reverse_stop() {
    let log = new_log();
    let mgr = LifecycleManager::new(
        ["a", "b", "c"].iter().map(|n| recorder(n, &log)).collect(),
        10.0,
    )
    .unwrap();
    mgr.start().await.unwrap();
    assert!(mgr.states().values().all(|s| *s == ComponentState::Running));
    assert!(mgr.uptime_seconds() >= 0.0);
    mgr.stop().await.unwrap();
    assert_eq!(
        entries(&log),
        ["start:a", "start:b", "start:c", "stop:c", "stop:b", "stop:a"]
    );
    assert!(mgr.states().values().all(|s| *s == ComponentState::Stopped));
}

#[tokio::test]
async fn start_failure_rolls_back_started_components() {
    let log = new_log();
    let failing = Arc::new(Recorder {
        name: "c".into(),
        log: log.clone(),
        fail_start: true,
        fail_stop: false,
    });
    let mgr = LifecycleManager::new(
        vec![
            recorder("a", &log),
            recorder("b", &log),
            failing,
            recorder("d", &log),
        ],
        10.0,
    )
    .unwrap();
    let err = mgr.start().await.unwrap_err();
    assert!(err.is(ErrorKind::Lifecycle));
    assert_eq!(err.details["component"], "c");
    assert_eq!(err.details["error_code"], "STORAGE_ERROR");
    assert_eq!(
        entries(&log),
        ["start:a", "start:b", "start:c", "stop:b", "stop:a"]
    );
    let states = mgr.states();
    assert_eq!(states["a"], ComponentState::Stopped);
    assert_eq!(states["b"], ComponentState::Stopped);
    assert_eq!(states["c"], ComponentState::Failed);
    assert_eq!(states["d"], ComponentState::Created);
}

#[tokio::test]
async fn stop_continues_after_failure_and_reports() {
    let log = new_log();
    let failing = Arc::new(Recorder {
        name: "b".into(),
        log: log.clone(),
        fail_start: false,
        fail_stop: true,
    });
    let mgr = LifecycleManager::new(
        vec![recorder("a", &log), failing, recorder("c", &log)],
        10.0,
    )
    .unwrap();
    mgr.start().await.unwrap();
    let err = mgr.stop().await.unwrap_err();
    assert!(err.is(ErrorKind::Lifecycle));
    let all = entries(&log);
    assert_eq!(&all[all.len() - 3..], ["stop:c", "stop:b", "stop:a"]);
    assert!(err.details["errors"]
        .to_string()
        .contains("b: InternalError"));
    assert_eq!(mgr.states()["b"], ComponentState::Failed);
}

#[tokio::test]
async fn stop_is_idempotent() {
    let log = new_log();
    let mgr = LifecycleManager::new(vec![recorder("a", &log)], 10.0).unwrap();
    mgr.start().await.unwrap();
    mgr.stop().await.unwrap();
    mgr.stop().await.unwrap();
    assert_eq!(entries(&log), ["start:a", "stop:a"]);
}

#[tokio::test]
async fn health_reflects_state() {
    let log = new_log();
    let mgr = LifecycleManager::new(vec![recorder("a", &log)], 10.0).unwrap();
    let before = mgr.component_health().await;
    assert_eq!(before[0].state, ComponentState::Created);
    assert!(!before[0].healthy);
    mgr.start().await.unwrap();
    let after = mgr.component_health().await;
    assert!(after[0].healthy);
    assert_eq!(after[0].detail.as_deref(), Some("a"));
    mgr.stop().await.unwrap();
}

#[test]
fn duplicate_names_rejected() {
    let log = new_log();
    let err = LifecycleManager::new(vec![recorder("a", &log), recorder("a", &log)], 10.0)
        .err()
        .expect("duplicate names must be refused");
    assert!(err.is(ErrorKind::Lifecycle));
}
