//! Registry of running operations shown in the dashboard (and cancellable from it).
//!
//! Python's `TaskRegistry.track(...)` context manager is [`TaskRegistry::track`], which returns a
//! [`TaskGuard`]: the task is listed until the guard is dropped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use uuid::Uuid;

use lai_contracts::base::utc_now;
use lai_contracts::tasks::{TaskInfo, TaskKind, TaskState, TaskTracker};

use crate::util::truncate_chars;

/// Called when the dashboard cancels a task (Python `CancelCallback`).
pub type CancelCallback = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

struct Entry {
    info: TaskInfo,
    cancel: Option<CancelCallback>,
}

type Tasks = Arc<Mutex<HashMap<Uuid, Entry>>>;

/// Keyword arguments of [`TaskRegistry::track`].
#[derive(Clone)]
pub struct TrackOptions {
    pub request_id: Option<Uuid>,
    pub client_name: Option<String>,
    pub cancel: Option<CancelCallback>,
    pub state: TaskState,
}

impl Default for TrackOptions {
    fn default() -> Self {
        Self {
            request_id: None,
            client_name: None,
            cancel: None,
            state: TaskState::Running,
        }
    }
}

impl TrackOptions {
    pub fn new(request_id: Option<Uuid>, client_name: Option<&str>) -> Self {
        Self {
            request_id,
            client_name: client_name.map(str::to_string),
            ..Self::default()
        }
    }

    pub fn cancel(mut self, cancel: CancelCallback) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn state(mut self, state: TaskState) -> Self {
        self.state = state;
        self
    }
}

/// Removes its task from the registry when dropped.
pub struct TaskGuard {
    id: Uuid,
    tasks: Tasks,
}

impl TaskGuard {
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.remove(&self.id);
        }
    }
}

#[derive(Default, Clone)]
pub struct TaskRegistry {
    tasks: Tasks,
    on_track: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// List a running operation until the returned guard is dropped.
    pub fn track(&self, kind: TaskKind, title: &str, options: TrackOptions) -> TaskGuard {
        let task_id = Uuid::new_v4();
        let info = TaskInfo {
            id: task_id,
            kind,
            title: truncate_chars(title, 200),
            state: options.state,
            started_at: utc_now(),
            request_id: options.request_id,
            client_name: options.client_name,
            cancellable: options.cancel.is_some(),
            detail: None,
        };
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(
            task_id,
            Entry {
                info,
                cancel: options.cancel,
            },
        );
        if let Some(told) = self.on_track.get() {
            told();
        }
        TaskGuard {
            id: task_id,
            tasks: self.tasks.clone(),
        }
    }

    /// Called whenever a task was added (set once, while the core is put together).
    pub fn set_on_track(&self, told: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.on_track.set(told);
    }

    pub fn is_empty(&self) -> bool {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub fn update(&self, task_id: Uuid, state: Option<TaskState>, detail: Option<&str>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = tasks.get_mut(&task_id) else {
            return;
        };
        if let Some(state) = state {
            entry.info.state = state;
        }
        if let Some(detail) = detail {
            entry.info.detail = Some(truncate_chars(detail, 500));
        }
    }

    pub fn list(&self) -> Vec<TaskInfo> {
        let mut out: Vec<TaskInfo> = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.info.clone())
            .collect();
        out.sort_by_key(|t| t.started_at);
        out
    }

    pub async fn cancel(&self, task_id: Uuid) -> bool {
        let callback = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = tasks.get_mut(&task_id) else {
                return false;
            };
            let Some(cancel) = entry.cancel.clone() else {
                return false;
            };
            entry.info.state = TaskState::Cancelling;
            cancel
        };
        callback().await;
        true
    }
}

#[async_trait]
impl TaskTracker for TaskRegistry {
    fn list(&self) -> Vec<TaskInfo> {
        TaskRegistry::list(self)
    }

    async fn cancel(&self, task_id: Uuid) -> bool {
        TaskRegistry::cancel(self, task_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn tracked_tasks_are_listed_updated_and_cancelled() {
        let registry = TaskRegistry::new();
        let called = Arc::new(AtomicBool::new(false));
        let flag = called.clone();
        let cancel: CancelCallback = Arc::new(move || {
            let flag = flag.clone();
            Box::pin(async move { flag.store(true, Ordering::SeqCst) })
        });
        let long = "x".repeat(300);
        let guard = registry.track(
            TaskKind::Generation,
            &long,
            TrackOptions::new(None, Some("chat"))
                .cancel(cancel)
                .state(TaskState::Queued),
        );
        let plain = registry.track(TaskKind::ModelLoad, "load", TrackOptions::default());
        let listed = registry.list();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].title.chars().count(), 200);
        assert!(listed[0].cancellable && !listed[1].cancellable);
        registry.update(guard.id(), Some(TaskState::Running), Some(&"d".repeat(600)));
        let info = &registry.list()[0];
        assert_eq!(info.state, TaskState::Running);
        assert_eq!(info.detail.as_ref().unwrap().len(), 500);
        assert!(!registry.cancel(plain.id()).await);
        assert!(registry.cancel(guard.id()).await);
        assert!(called.load(Ordering::SeqCst));
        assert_eq!(registry.list()[0].state, TaskState::Cancelling);
        drop(guard);
        drop(plain);
        assert!(registry.list().is_empty());
        assert!(!registry.cancel(Uuid::new_v4()).await);
    }
}
