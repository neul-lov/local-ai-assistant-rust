//! System pressure through `LAINativeHelper` (Phase 8).
//!
//! `system.pressure` answers a [`PressureSample`]: the kernel's memory-pressure level and free
//! memory (`host_statistics64`), the one-minute load average per active core, the thermal state
//! (`ProcessInfo.thermalState`), and the power source with the battery charge (IOKit) and Low Power
//! Mode. It is read-only.
//!
//! Like the Keychain and automation hosts this runs its own helper process, started on first use
//! and stopped after [`PRESSURE_IDLE`] without use. The governor samples every few seconds, so
//! while adaptive throttling is on one helper stays up; turning it off stops the helper.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::governor::{OwnPidsSource, PressureSample, PressureSource};
use lai_contracts::components::screen::ScreenHelper;
use lai_contracts::errors::{LaiError, LaiResult};
use serde_json::json;

use crate::{HelperCommand, HelperResolver, SubprocessScreenHelper, REQUEST_TIMEOUT};

/// How long the pressure helper stays up after its last sample.
pub const PRESSURE_IDLE: Duration = Duration::from_secs(30);

struct State {
    helper: tokio::sync::Mutex<Option<Arc<SubprocessScreenHelper>>>,
    generation: AtomicU64,
}

/// [`PressureSource`] over the native helper's `system.pressure`.
pub struct NativePressure {
    resolver: HelperResolver,
    log_path: Option<PathBuf>,
    idle: Duration,
    state: Arc<State>,
    own_pids: std::sync::RwLock<Option<OwnPidsSource>>,
}

impl NativePressure {
    pub fn new(command: Option<HelperCommand>, log_path: Option<PathBuf>) -> Self {
        Self::with_resolver(Arc::new(move || command.clone()), log_path, PRESSURE_IDLE)
    }

    /// `idle` is raised to at least three sample intervals by the caller when needed.
    pub fn with_resolver(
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
            own_pids: std::sync::RwLock::new(None),
        }
    }

    /// The assistant's own processes (this core included), sent so the helper can leave their GPU
    /// time out of the other apps' share.
    fn excluded_pids(&self) -> Vec<i64> {
        let mut pids = vec![i64::from(std::process::id())];
        if let Some(source) = self
            .own_pids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            pids.extend(source());
        }
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    async fn helper(&self) -> LaiResult<Arc<SubprocessScreenHelper>> {
        let mut guard = self.state.helper.lock().await;
        if let Some(helper) = guard.as_ref().filter(|h| h.is_running()) {
            return Ok(helper.clone());
        }
        let Some(command) = (self.resolver)() else {
            return Err(LaiError::not_found(
                "the pressure helper (LAINativeHelper) was not found",
            ));
        };
        let helper =
            Arc::new(SubprocessScreenHelper::start(&command, self.log_path.as_deref()).await?);
        *guard = Some(helper.clone());
        Ok(helper)
    }

    fn schedule_idle_stop(&self, generation: u64) {
        let state = self.state.clone();
        let idle = self.idle;
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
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
}

#[async_trait]
impl PressureSource for NativePressure {
    fn name(&self) -> &str {
        "native"
    }

    async fn sample(&self) -> LaiResult<PressureSample> {
        let generation = self.state.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let helper = self.helper().await?;
        let result = helper
            .call(
                "system.pressure",
                json!({"exclude_pids": self.excluded_pids()}),
                REQUEST_TIMEOUT,
            )
            .await;
        self.schedule_idle_stop(generation);
        serde_json::from_value(result?).map_err(|e| {
            LaiError::internal("the pressure helper sent an invalid answer")
                .detail("error", e.to_string())
        })
    }

    async fn running_pid(&self) -> Option<i64> {
        let guard = self.state.helper.lock().await;
        guard
            .as_ref()
            .filter(|h| h.is_running())
            .and_then(|h| h.pid())
    }

    fn set_own_pids(&self, source: OwnPidsSource) {
        *self.own_pids.write().unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    async fn stop(&self) {
        self.state.generation.fetch_add(1, Ordering::SeqCst);
        let helper = self.state.helper.lock().await.take();
        if let Some(helper) = helper {
            helper.stop().await;
        }
    }
}
