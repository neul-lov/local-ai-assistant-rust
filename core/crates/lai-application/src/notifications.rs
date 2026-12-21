//! Native UI push channel: the core's outbox of notifications for the macOS app.
//!
//! * The app sends `ui.subscribe` on every (re)connect. Unacknowledged notifications that have not
//!   expired come back in the reply; new ones are pushed as `ui.notification` events to every
//!   subscribed connection. The app acknowledges what it has handled with `ui.ack`.
//! * Notifications are written to SQLite (`ui_notifications`) before they are pushed, so an app that
//!   was disconnected — or a core that restarted — still delivers them within their 600 s lifetime.
//! * Producers: approvals (waiting / resolved), agent task updates (finished, failed, waiting for
//!   approval) and the browser (sessions closed by the core).
//! * Approvals need a person to see them. When no app is subscribed for
//!   `ui.approval_disconnect_grace_seconds`, waiting approvals are denied ("no UI connected"), and so
//!   are new ones once that time has passed.
//! * The `ui.show_notifications` setting travels with each notification; the app posts a macOS
//!   notification only when it is on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use tokio::task::JoinHandle;
use uuid::Uuid;

use lai_contracts::base::utc_now;
use lai_contracts::components::agent_core::{AgentTaskRecord, AgentTaskStatus};
use lai_contracts::components::native_ui::{
    NewUINotification, NotificationLevel, NotificationOutbox, UIConnections, UINotificationKind,
    UIPushNotification, NOTIFICATION_TTL_SECONDS,
};
use lai_contracts::components::permissions::PendingApproval;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::UINotificationPayload;
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::JsonValue;

use crate::permissions::{ApprovalListener, PermissionService};
use crate::util::{truncate_chars, truthy};

pub const NO_UI_REASON: &str = "no UI connected";
const REPLAY_LIMIT: i64 = 500;
const PURGE_EVERY: Duration = Duration::from_secs(3600);

/// Reads a setting value by key (Python `Setting = Callable[[str], object]`).
pub type Setting = Arc<dyn Fn(&str) -> JsonValue + Send + Sync>;

fn unsafe_display(c: char) -> bool {
    matches!(c,
        '\u{00}'..='\u{09}' | '\u{0b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Plain text for a notification banner: no control or direction-override characters, which could
/// make a banner read differently from what it says (e.g. reversed file names).
pub fn display(text: &str) -> String {
    text.chars().filter(|c| !unsafe_display(*c)).collect()
}

pub struct NotificationService {
    me: Weak<NotificationService>,
    outbox: Arc<dyn NotificationOutbox>,
    permissions: Arc<PermissionService>,
    setting: Setting,
    connections: RwLock<Option<Arc<dyn UIConnections>>>,
    /// connection id → the `ui.subscribe` request id its events carry
    subscribers: Mutex<IndexMap<Uuid, Uuid>>,
    deny_timer: Mutex<Option<JoinHandle<()>>>,
    purge_task: Mutex<Option<JoinHandle<()>>>,
    /// Set once the grace period ran out with nobody subscribed; cleared by a subscribe.
    ui_absent: AtomicBool,
    seen_states: Mutex<IndexMap<Uuid, AgentTaskStatus>>,
}

impl NotificationService {
    pub fn new(
        outbox: Arc<dyn NotificationOutbox>,
        permissions: Arc<PermissionService>,
        setting: Setting,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            outbox,
            permissions,
            setting,
            connections: RwLock::new(None),
            subscribers: Mutex::new(IndexMap::new()),
            deny_timer: Mutex::new(None),
            purge_task: Mutex::new(None),
            ui_absent: AtomicBool::new(false),
            seen_states: Mutex::new(IndexMap::new()),
        })
    }

    // ------------------------------------------------------------------ wiring

    pub fn attach(&self, connections: Arc<dyn UIConnections>) {
        *self.connections.write().unwrap_or_else(|e| e.into_inner()) = Some(connections.clone());
        let me = self.me.clone();
        connections.add_disconnect_listener(Box::new(move |connection_id| {
            let me = me.clone();
            Box::pin(async move {
                if let Some(me) = me.upgrade() {
                    me.on_disconnect(connection_id).await;
                }
            })
        }));
    }

    /// The listener to add to the permission service (`permissions.listeners.append(on_approval)`).
    pub fn approval_listener(&self) -> ApprovalListener {
        let me = self.me.clone();
        Arc::new(move |approval, allowed, reason| {
            let me = me.clone();
            Box::pin(async move {
                if let Some(me) = me.upgrade() {
                    if let Err(exc) = me.on_approval(approval, allowed, &reason).await {
                        log::warn!("ui.approval_notification_failed error={exc}");
                    }
                }
            })
        })
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn has_subscribers(&self) -> bool {
        self.subscriber_count() > 0
    }

    fn grace(&self) -> i64 {
        (self.setting)("ui.approval_disconnect_grace_seconds")
            .as_i64()
            .unwrap_or(0)
    }

    fn show(&self) -> bool {
        truthy(&(self.setting)("ui.show_notifications"))
    }

    async fn purge_loop(me: Weak<Self>) {
        loop {
            tokio::time::sleep(PURGE_EVERY).await;
            let Some(me) = me.upgrade() else {
                return;
            };
            let _ = me.outbox.purge(utc_now()).await;
        }
    }

    // ------------------------------------------------------------------ IPC

    /// `(last_seq, notifications to replay, disconnect grace seconds)`.
    pub async fn subscribe(
        &self,
        ctx: &RequestContext,
        after_seq: i64,
    ) -> LaiResult<(i64, Vec<UIPushNotification>, i64)> {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ctx.connection_id, ctx.request_id);
        self.ui_absent.store(false, Ordering::SeqCst);
        if let Some(timer) = self
            .deny_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            timer.abort();
        }
        let now = utc_now();
        let pending = self.outbox.pending(after_seq, now, REPLAY_LIMIT).await?;
        self.outbox
            .mark_delivered(pending.iter().map(|n| n.seq).collect(), now)
            .await?;
        let show = self.show();
        let replay = pending
            .into_iter()
            .map(|mut n| {
                n.show_system_notification = show;
                n
            })
            .collect();
        Ok((self.outbox.last_seq().await?, replay, self.grace()))
    }

    pub async fn ack(&self, seqs: &[i64]) -> LaiResult<i64> {
        let mut unique: Vec<i64> = seqs.to_vec();
        unique.sort_unstable();
        unique.dedup();
        self.outbox.ack(unique, utc_now()).await
    }

    async fn on_disconnect(&self, connection_id: Uuid) {
        let mut subscribers = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        if subscribers.shift_remove(&connection_id).is_some() && subscribers.is_empty() {
            drop(subscribers);
            self.arm_deny_timer();
        }
    }

    // ------------------------------------------------------------------ publishing

    pub async fn publish(&self, notification: NewUINotification) -> LaiResult<UIPushNotification> {
        let stored = self
            .outbox
            .add(notification, utc_now(), NOTIFICATION_TTL_SECONDS)
            .await?;
        let mut pushed = stored.clone();
        pushed.show_system_notification = self.show();
        let mut delivered = false;
        let connections = self
            .connections
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(connections) = connections {
            let targets: Vec<(Uuid, Uuid)> = self
                .subscribers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(c, r)| (*c, *r))
                .collect();
            for (connection_id, request_id) in targets {
                let event = ServerEnvelope::response(
                    request_id,
                    ServerMessage::UINotification(UINotificationPayload {
                        notification: pushed.clone(),
                    }),
                );
                if connections.send_to(connection_id, event).await {
                    delivered = true;
                } else {
                    self.subscribers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .shift_remove(&connection_id);
                }
            }
        }
        if delivered {
            let _ = self
                .outbox
                .mark_delivered(vec![stored.seq], utc_now())
                .await;
        }
        Ok(pushed)
    }

    // ------------------------------------------------------------------ producers

    pub async fn on_approval(
        &self,
        approval: PendingApproval,
        allowed: Option<bool>,
        reason: &str,
    ) -> LaiResult<()> {
        let Some(allowed) = allowed else {
            if !self.has_subscribers() && self.ui_absent.load(Ordering::SeqCst) {
                // Nobody can see it: deny at once instead of letting the task wait for the timeout.
                self.permissions
                    .deny_pending(approval.id, NO_UI_REASON)
                    .await;
                return Ok(());
            }
            let what_source = approval
                .preview
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(approval.resource.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or(approval.capability.as_str());
            let what = truncate_chars(&display(what_source), 300);
            let mut body = format!(
                "{}\n{}",
                truncate_chars(&display(&approval.purpose), 300),
                what
            );
            if approval.confirm {
                body.push_str("\nNeeds your explicit confirmation in the app.");
            }
            let mut note = NewUINotification::new(
                UINotificationKind::ApprovalRequired,
                if approval.confirm {
                    "Confirmation needed"
                } else {
                    "Approval needed"
                },
                truncate_chars(&body, 4096),
            );
            note.level = NotificationLevel::Warning;
            note.approval_id = Some(approval.id);
            note.task_id = approval.task_id;
            note.confirm = approval.confirm;
            self.publish(note).await?;
            if !self.has_subscribers() {
                self.arm_deny_timer();
            }
            return Ok(());
        };
        // Resolved: the "approval needed" notification is done.
        self.outbox.ack_for_approval(approval.id, utc_now()).await?;
        let mut note = NewUINotification::new(
            UINotificationKind::ApprovalResolved,
            if allowed { "Approved" } else { "Not approved" },
            format!(
                "{}: {}",
                approval.capability,
                truncate_chars(&display(reason), 200)
            ),
        );
        note.approval_id = Some(approval.id);
        note.task_id = approval.task_id;
        note.confirm = approval.confirm;
        self.publish(note).await?;
        Ok(())
    }

    pub async fn on_task(&self, record: &AgentTaskRecord) -> LaiResult<()> {
        {
            let mut seen = self.seen_states.lock().unwrap_or_else(|e| e.into_inner());
            if seen.get(&record.id) == Some(&record.status) {
                return Ok(());
            }
            seen.insert(record.id, record.status);
            if seen.len() > 1000 {
                seen.shift_remove_index(0);
            }
        }
        let (title, level) = match record.status {
            AgentTaskStatus::Succeeded => ("Task finished", NotificationLevel::Info),
            AgentTaskStatus::Failed => ("Task failed", NotificationLevel::Error),
            AgentTaskStatus::Cancelled => ("Task cancelled", NotificationLevel::Info),
            AgentTaskStatus::Interrupted => ("Task interrupted", NotificationLevel::Warning),
            AgentTaskStatus::WaitingApproval => {
                ("Task waiting for approval", NotificationLevel::Warning)
            }
            _ => return Ok(()),
        };
        let detail = match (&record.status, &record.error) {
            (AgentTaskStatus::Failed, Some(error)) if !error.is_empty() => error.as_str(),
            _ => "",
        };
        let mut body = truncate_chars(&display(&record.goal), 300);
        if !detail.is_empty() {
            body.push('\n');
            body.push_str(&truncate_chars(&display(detail), 300));
        }
        let mut note = NewUINotification::new(UINotificationKind::TaskUpdate, title, body);
        note.level = level;
        note.task_id = Some(record.id);
        self.publish(note).await?;
        Ok(())
    }

    pub async fn on_browser_closed(&self, _session_id: Uuid, reason: &str) -> LaiResult<()> {
        if matches!(
            reason,
            "agent task finished" | "core stopping" | "closed by user"
        ) {
            return Ok(()); // expected: nothing to tell
        }
        self.publish(NewUINotification::new(
            UINotificationKind::Browser,
            "Browser session closed",
            format!(
                "A browser session was closed: {}.",
                truncate_chars(reason, 200)
            ),
        ))
        .await?;
        Ok(())
    }

    // ------------------------------------------------------------------ auto-deny without a UI

    fn arm_deny_timer(&self) {
        let mut timer = self.deny_timer.lock().unwrap_or_else(|e| e.into_inner());
        if timer.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let me = self.me.clone();
        let grace = self.grace().max(0) as u64;
        *timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(grace)).await;
            if let Some(me) = me.upgrade() {
                me.deny_after_grace().await;
            }
        }));
    }

    async fn deny_after_grace(&self) {
        if self.has_subscribers() {
            return;
        }
        self.ui_absent.store(true, Ordering::SeqCst);
        for approval in self.permissions.pending() {
            self.permissions
                .deny_pending(approval.id, NO_UI_REASON)
                .await;
        }
    }
}

#[async_trait]
impl Component for NotificationService {
    fn name(&self) -> &str {
        "ui_notifications"
    }

    async fn start(&self) -> LaiResult<()> {
        let _ = self.outbox.purge(utc_now()).await;
        *self.purge_task.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(tokio::spawn(Self::purge_loop(self.me.clone())));
        // Nobody can be subscribed yet: approvals asked before the app connects get the grace period.
        self.arm_deny_timer();
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        let tasks = [
            self.deny_timer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
            self.purge_task
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        ];
        for task in tasks.into_iter().flatten() {
            task.abort();
            let _ = task.await;
        }
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        HealthCheck::ok_with(format!(
            "{} app connection(s) subscribed",
            self.subscriber_count()
        ))
    }
}
