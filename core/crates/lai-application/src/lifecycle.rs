//! Ordered startup / reverse-order shutdown of core components.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::json;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::dispatch::HealthProvider;
use lai_contracts::errors::{json_list, ErrorKind, LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, ComponentHealth, ComponentState, HealthCheck};
use lai_contracts::{json_map, JsonMap};

use crate::util::python_error_type;

/// Starts components in declaration order and stops them in reverse.
///
/// If a component fails to start, every component already started is stopped (reverse order) and
/// a lifecycle error is returned, so the process never runs half-initialized. Shutdown always
/// attempts every component and reports all failures together.
pub struct LifecycleManager {
    components: Vec<Arc<dyn Component>>,
    states: Mutex<IndexMap<String, ComponentState>>,
    stop_timeout: Duration,
    started_at: Mutex<Option<Instant>>,
    lock: tokio::sync::Mutex<()>,
}

impl LifecycleManager {
    /// `stop_timeout_s` is Python's keyword default `10.0`.
    pub fn new(components: Vec<Arc<dyn Component>>, stop_timeout_s: f64) -> LaiResult<Self> {
        let names: Vec<String> = components.iter().map(|c| c.name().to_string()).collect();
        let unique: HashSet<&String> = names.iter().collect();
        if unique.len() != names.len() {
            return Err(LaiError::lifecycle("component names must be unique")
                .detail("names", json_list(names)));
        }
        let states = names
            .iter()
            .map(|n| (n.clone(), ComponentState::Created))
            .collect();
        Ok(Self {
            components,
            states: Mutex::new(states),
            stop_timeout: Duration::from_secs_f64(stop_timeout_s),
            started_at: Mutex::new(None),
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn states(&self) -> IndexMap<String, ComponentState> {
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn state(&self, name: &str) -> ComponentState {
        self.states.lock().unwrap_or_else(|e| e.into_inner())[name]
    }

    fn set_state(&self, name: &str, state: ComponentState) {
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), state);
    }

    pub fn uptime_seconds(&self) -> f64 {
        self.started_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    pub async fn start(&self) -> LaiResult<()> {
        let _guard = self.lock.lock().await;
        let mut started: Vec<Arc<dyn Component>> = Vec::new();
        for component in &self.components {
            let name = component.name().to_string();
            if self.state(&name) == ComponentState::Running {
                started.push(component.clone());
                continue;
            }
            self.set_state(&name, ComponentState::Starting);
            log::info!("lifecycle.starting component={name}");
            if let Err(exc) = component.start().await {
                self.set_state(&name, ComponentState::Failed);
                log::error!("lifecycle.start_failed component={name} error={exc}");
                started.reverse();
                self.stop_components(&started).await;
                if exc.is(ErrorKind::Lifecycle) {
                    return Err(exc);
                }
                return Err(
                    LaiError::lifecycle(format!("component '{name}' failed to start")).details(
                        json_map! {
                            "component" => name,
                            "error_type" => python_error_type(&exc),
                            "error_code" => exc.code.as_str(),
                            "error" => exc.message,
                        },
                    ),
                );
            }
            self.set_state(&name, ComponentState::Running);
            started.push(component.clone());
        }
        *self.started_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let names: Vec<&str> = started.iter().map(|c| c.name()).collect();
        log::info!("lifecycle.started components={names:?}");
        Ok(())
    }

    pub async fn stop(&self) -> LaiResult<()> {
        let _guard = self.lock.lock().await;
        let to_stop: Vec<Arc<dyn Component>> = self
            .components
            .iter()
            .rev()
            .filter(|c| {
                matches!(
                    self.state(c.name()),
                    ComponentState::Running | ComponentState::Starting
                )
            })
            .cloned()
            .collect();
        let errors = self.stop_components(&to_stop).await;
        *self.started_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if !errors.is_empty() {
            return Err(LaiError::lifecycle("one or more components failed to stop")
                .detail("errors", json_list(errors)));
        }
        Ok(())
    }

    async fn stop_components(&self, components: &[Arc<dyn Component>]) -> Vec<String> {
        let mut errors = Vec::new();
        for component in components {
            let name = component.name().to_string();
            self.set_state(&name, ComponentState::Stopping);
            log::info!("lifecycle.stopping component={name}");
            let outcome = tokio::time::timeout(self.stop_timeout, component.stop()).await;
            let failure = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(exc)) => Some(format!(
                    "{name}: {}: {}",
                    python_error_type(&exc),
                    exc.message
                )),
                Err(_) => Some(format!("{name}: TimeoutError: ")),
            };
            if let Some(failure) = failure {
                self.set_state(&name, ComponentState::Failed);
                log::error!("lifecycle.stop_failed component={name} error={failure}");
                errors.push(failure);
                continue;
            }
            self.set_state(&name, ComponentState::Stopped);
        }
        errors
    }

    pub async fn component_health(&self) -> Vec<ComponentHealth> {
        let mut report = Vec::new();
        for component in &self.components {
            let state = self.state(component.name());
            let (healthy, detail) = if state == ComponentState::Running {
                match tokio::time::timeout(Duration::from_secs(2), component.check_health()).await {
                    Ok(check) => (check.healthy, check.detail),
                    Err(_) => (false, Some("health check failed: TimeoutError".to_string())),
                }
            } else {
                (false, None)
            };
            report.push(ComponentHealth {
                name: component.name().to_string(),
                state,
                healthy,
                detail,
            });
        }
        report
    }
}

#[async_trait]
impl HealthProvider for LifecycleManager {
    async fn component_health(&self) -> Vec<ComponentHealth> {
        LifecycleManager::component_health(self).await
    }

    fn uptime_seconds(&self) -> f64 {
        LifecycleManager::uptime_seconds(self)
    }
}

/// Component that records `core.started` / `core.stopping` in the audit log.
///
/// Place it right after the database so its `stop` runs while storage is still available.
pub struct AuditLifecycleMarker {
    audit: Arc<dyn AuditSink>,
    version: String,
    running: Mutex<bool>,
    recovery: Option<RecoverySource>,
}

/// What the database did at startup to recover from corruption, if anything (`None`: nothing).
pub type RecoverySource = Arc<dyn Fn() -> Option<JsonMap> + Send + Sync>;

impl AuditLifecycleMarker {
    pub fn new(audit: Arc<dyn AuditSink>, version: impl Into<String>) -> Self {
        Self {
            audit,
            version: version.into(),
            running: Mutex::new(false),
            recovery: None,
        }
    }

    /// Phase 9: also record `storage.recovered` when the database had to be restored from a
    /// backup or reinitialized at startup. The audit log itself came back from the backup (or
    /// was recreated), so without this event nothing in it would show that a recovery happened.
    pub fn with_recovery(mut self, recovery: RecoverySource) -> Self {
        self.recovery = Some(recovery);
        self
    }
}

#[async_trait]
impl Component for AuditLifecycleMarker {
    fn name(&self) -> &str {
        "audit_marker"
    }

    async fn start(&self) -> LaiResult<()> {
        self.audit
            .record(
                AuditEvent::new("core.started", "core", AuditOutcome::Success)
                    .with_details(json_map! {"version" => json!(self.version)}),
            )
            .await?;
        if let Some(details) = self.recovery.as_ref().and_then(|source| source()) {
            self.audit
                .record(
                    AuditEvent::new("storage.recovered", "core", AuditOutcome::Failure)
                        .with_details(details),
                )
                .await?;
        }
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = true;
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        {
            let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
            if !*running {
                return Ok(());
            }
            *running = false;
        }
        self.audit
            .record(AuditEvent::new(
                "core.stopping",
                "core",
                AuditOutcome::Success,
            ))
            .await
    }

    async fn check_health(&self) -> HealthCheck {
        HealthCheck {
            healthy: *self.running.lock().unwrap_or_else(|e| e.into_inner()),
            detail: None,
        }
    }
}
