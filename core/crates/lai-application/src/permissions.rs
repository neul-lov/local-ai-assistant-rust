//! Permission Manager: grants (once / session / persistent) and user approvals.
//!
//! `request` first consults existing grants; otherwise it creates a pending approval that the
//! Native UI shows (dashboard) and waits for the user's decision, denying on timeout. Every decision
//! is audited. Only persistent grants are written to SQLite; none of them contain secrets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use indexmap::IndexMap;
use tokio::sync::oneshot;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::utc_now;
use lai_contracts::components::permissions::{
    Capability, GrantScope, PendingApproval, PermissionDecision, PermissionGrant,
    PermissionGrantStore, PermissionRequest,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::json_map;
use lai_contracts::tasks::TaskKind;

use crate::tasks::{CancelCallback, TaskRegistry, TrackOptions};
use crate::util::truncate_chars;

/// `(approval, allowed — None while it waits —, reason)`; errors of a listener are ignored.
pub type ApprovalListener =
    Arc<dyn Fn(PendingApproval, Option<bool>, String) -> BoxFuture<'static, ()> + Send + Sync>;

pub type TimeoutSource = Arc<dyn Fn() -> i64 + Send + Sync>;

type Decision = (bool, GrantScope);

struct Pending {
    approval: PendingApproval,
    /// `None` once the decision was made (Python's `future.done()`).
    sender: Option<oneshot::Sender<Decision>>,
}

#[derive(Default)]
struct State {
    session_grants: IndexMap<Uuid, PermissionGrant>,
    pending: HashMap<Uuid, Pending>,
    /// Why a pending approval was denied by the core itself (e.g. no UI connected).
    core_denials: HashMap<Uuid, String>,
}

pub struct PermissionService {
    store: Arc<dyn PermissionGrantStore>,
    audit: Arc<dyn AuditSink>,
    tasks: TaskRegistry,
    timeout: TimeoutSource,
    state: Arc<Mutex<State>>,
    /// Told when an approval starts waiting (`allowed` is None) and when it is resolved.
    listeners: Arc<Mutex<Vec<ApprovalListener>>>,
}

/// Cleans up a pending approval if the waiting request is dropped (Python's `finally` and the
/// "cancelled" notification on `BaseException`).
struct PendingGuard {
    id: Uuid,
    approval: Option<PendingApproval>,
    state: Arc<Mutex<State>>,
    listeners: Arc<Mutex<Vec<ApprovalListener>>>,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(&self.id);
            state.core_denials.remove(&self.id);
        }
        if let Some(approval) = self.approval.take() {
            let listeners: Vec<ApprovalListener> =
                self.listeners.lock().map(|l| l.clone()).unwrap_or_default();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    for listener in listeners {
                        listener(approval.clone(), Some(false), "cancelled".to_string()).await;
                    }
                });
            }
        }
    }
}

impl PermissionService {
    pub fn new(
        store: Arc<dyn PermissionGrantStore>,
        audit: Arc<dyn AuditSink>,
        tasks: TaskRegistry,
        timeout_seconds: TimeoutSource,
    ) -> Self {
        Self {
            store,
            audit,
            tasks,
            timeout: timeout_seconds,
            state: Arc::new(Mutex::new(State::default())),
            listeners: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Python's `listeners.append(...)`.
    pub fn add_listener(&self, listener: ApprovalListener) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    async fn tell(&self, approval: &PendingApproval, allowed: Option<bool>, reason: &str) {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(approval.clone(), allowed, reason.to_string()).await;
        }
    }

    fn matches(grant: &PermissionGrant, capability: Capability, resource: Option<&str>) -> bool {
        if grant.capability != capability {
            return false;
        }
        if grant.expires_at.is_some_and(|e| e <= utc_now()) {
            return false;
        }
        grant.resource.is_none() || grant.resource.as_deref() == resource
    }

    async fn existing(&self, request: &PermissionRequest) -> LaiResult<Option<PermissionGrant>> {
        if request.fresh {
            // Tainted task: an earlier approval (once, for the session or always) does not cover
            // this call, so the user is asked again.
            return Ok(None);
        }
        let resource = request.resource.as_deref();
        let session = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_grants
            .values()
            .find(|g| Self::matches(g, request.capability, resource))
            .cloned();
        if session.is_some() {
            return Ok(session);
        }
        Ok(self
            .store
            .list()
            .await?
            .into_iter()
            .find(|g| Self::matches(g, request.capability, resource)))
    }

    pub async fn check(&self, request: &PermissionRequest) -> LaiResult<PermissionDecision> {
        if let Some(grant) = self.existing(request).await? {
            return Ok(PermissionDecision {
                capability: request.capability,
                allowed: true,
                scope: Some(grant.scope),
                reason: format!("existing {} grant", grant.scope),
                decided_at: utc_now(),
                expires_at: grant.expires_at,
            });
        }
        Ok(PermissionDecision {
            capability: request.capability,
            allowed: false,
            scope: None,
            reason: "no grant".to_string(),
            decided_at: utc_now(),
            expires_at: None,
        })
    }

    pub async fn request(&self, request: PermissionRequest) -> LaiResult<PermissionDecision> {
        // An irreversible action (confirm tier) is never covered by an earlier grant: ask every time.
        if !request.confirm {
            let existing = self.check(&request).await?;
            if existing.allowed {
                self.record(
                    &request,
                    "permission.check",
                    AuditOutcome::Success,
                    &existing.reason,
                    None,
                )
                .await?;
                return Ok(existing);
            }
        }
        let mut timeout = (self.timeout)() as f64;
        if let Some(max_wait) = request.max_wait_seconds {
            timeout = timeout.min(max_wait);
        }
        let now = utc_now();
        let approval = PendingApproval {
            id: Uuid::new_v4(),
            capability: request.capability,
            requester: request.requester.clone(),
            purpose: request.purpose.clone(),
            resource: request.resource.clone(),
            request_id: request.request_id,
            created_at: now,
            expires_at: now.plus_seconds(timeout),
            task_id: request.task_id,
            goal: request.goal.clone(),
            preview: request.preview.clone(),
            confirm: request.confirm,
        };
        let (sender, receiver) = oneshot::channel::<Decision>();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .insert(
                approval.id,
                Pending {
                    approval: approval.clone(),
                    sender: Some(sender),
                },
            );
        let mut guard = PendingGuard {
            id: approval.id,
            approval: Some(approval.clone()),
            state: self.state.clone(),
            listeners: self.listeners.clone(),
        };

        let deny_state = self.state.clone();
        let approval_id = approval.id;
        let deny: CancelCallback = Arc::new(move || {
            let sender = deny_state.lock().ok().and_then(|mut s| {
                s.pending
                    .get_mut(&approval_id)
                    .and_then(|p| p.sender.take())
            });
            if let Some(sender) = sender {
                let _ = sender.send((false, GrantScope::Once));
            }
            Box::pin(async {})
        });

        self.tell(&approval, None, "waiting").await;
        let (allowed, mut scope, reason) = {
            let _task = self.tasks.track(
                TaskKind::ApprovalWait,
                &format!("Waiting for approval: {}", request.capability),
                TrackOptions::new(request.request_id, Some(&request.requester)).cancel(deny),
            );
            let wait = Duration::from_secs_f64(timeout.max(0.0));
            match tokio::time::timeout(wait, receiver).await {
                Ok(Ok((allowed, scope))) => {
                    let mut reason = if allowed {
                        "approved by user".to_string()
                    } else {
                        "denied by user".to_string()
                    };
                    if let Some(core) = self
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .core_denials
                        .get(&approval.id)
                    {
                        reason = core.clone();
                    }
                    (allowed, scope, reason)
                }
                Ok(Err(_)) | Err(_) => (false, GrantScope::Once, "approval timed out".to_string()),
            }
        };
        // Completed normally: the guard only cleans up, it does not report a cancellation.
        guard.approval = None;
        drop(guard);

        self.tell(&approval, Some(allowed), &reason).await;
        if request.confirm {
            scope = GrantScope::Once; // never remembered (decide() refuses other scopes anyway)
        }
        if allowed && scope != GrantScope::Once {
            let grant = PermissionGrant {
                id: Uuid::new_v4(),
                capability: request.capability,
                scope,
                resource: request.resource.clone(),
                requester: request.requester.clone(),
                granted_at: utc_now(),
                expires_at: None,
            };
            if scope == GrantScope::Persistent {
                self.store.add(grant).await?;
            } else {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .session_grants
                    .insert(grant.id, grant);
            }
        }
        let outcome = if allowed {
            AuditOutcome::Success
        } else {
            AuditOutcome::Denied
        };
        self.record(
            &request,
            "permission.decision",
            outcome,
            &reason,
            Some(scope),
        )
        .await?;
        Ok(PermissionDecision {
            capability: request.capability,
            allowed,
            scope: if allowed { Some(scope) } else { None },
            reason,
            decided_at: utc_now(),
            expires_at: None,
        })
    }

    pub fn pending(&self) -> Vec<PendingApproval> {
        let mut out: Vec<PendingApproval> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .values()
            .map(|p| p.approval.clone())
            .collect();
        out.sort_by_key(|a| a.created_at);
        out
    }

    pub async fn decide(
        &self,
        approval_id: Uuid,
        allow: bool,
        scope: GrantScope,
        confirm: bool,
    ) -> LaiResult<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let pending = match state.pending.get_mut(&approval_id) {
            Some(p) if p.sender.is_some() => p,
            _ => {
                return Err(LaiError::not_found("no such pending approval")
                    .detail("approval_id", approval_id.to_string()));
            }
        };
        if allow && pending.approval.confirm {
            // Irreversible: the UI must ask the user to confirm explicitly, and the approval covers
            // this one action only.
            if !confirm {
                return Err(LaiError::protocol(
                    "this action cannot be undone: allow it with confirm=true",
                )
                .detail("approval_id", approval_id.to_string()));
            }
            if scope != GrantScope::Once {
                return Err(
                    LaiError::protocol("an irreversible action can only be allowed once")
                        .detail("approval_id", approval_id.to_string()),
                );
            }
        }
        if let Some(sender) = pending.sender.take() {
            let _ = sender.send((allow, scope));
        }
        Ok(())
    }

    /// Deny a waiting approval on the core's own behalf (the user never saw it).
    pub async fn deny_pending(&self, approval_id: Uuid, reason: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let sender = match state.pending.get_mut(&approval_id) {
            Some(p) => p.sender.take(),
            None => None,
        };
        let Some(sender) = sender else {
            return false;
        };
        state
            .core_denials
            .insert(approval_id, truncate_chars(reason, 200));
        let _ = sender.send((false, GrantScope::Once));
        true
    }

    pub async fn list_grants(&self) -> LaiResult<Vec<PermissionGrant>> {
        let mut out: Vec<PermissionGrant> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_grants
            .values()
            .cloned()
            .collect();
        out.extend(self.store.list().await?);
        Ok(out)
    }

    pub async fn revoke(&self, grant_id: Uuid, actor: &str) -> LaiResult<bool> {
        let in_session = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_grants
            .shift_remove(&grant_id)
            .is_some();
        let removed = in_session || self.store.remove(grant_id).await?;
        if removed {
            let _ = self
                .audit
                .record(
                    AuditEvent::new("permission.revoke", actor, AuditOutcome::Success)
                        .with_details(json_map! {"grant_id" => grant_id.to_string()}),
                )
                .await;
        }
        Ok(removed)
    }

    async fn record(
        &self,
        request: &PermissionRequest,
        event_type: &str,
        outcome: AuditOutcome,
        reason: &str,
        scope: Option<GrantScope>,
    ) -> LaiResult<()> {
        let event = AuditEvent::new(event_type, &request.requester, outcome)
            .with_request(request.request_id)
            .with_details(json_map! {
                "capability" => request.capability.as_str(),
                "resource" => request.resource.clone(),
                "reason" => reason,
                "scope" => scope.map(|s| s.as_str()),
                "task_id" => request.task_id.map(|t| t.to_string()),
                "confirm" => request.confirm,
            });
        self.audit.record(event).await
    }
}
