//! Request correlation scopes (runtime part of Python `lai_core.contracts.correlation`).
//!
//! Python keeps `request_id_var` / `connection_id_var` in `ContextVar`s, which asyncio copies into
//! every task it creates. Here one [`Correlation`] value lives in a `tokio::task_local!`; scopes
//! are entered with [`scope`] / [`with_request_id`] / [`with_connection_id`]. A task-local is not
//! inherited by `tokio::spawn`, so use [`spawn`] (or [`inherit`]) to carry the ids into new tasks
//! the way asyncio did.

use std::future::Future;

pub use lai_contracts::correlation::{Correlation, CONNECTION_ID_VAR, REQUEST_ID_VAR};

tokio::task_local! {
    static CORRELATION: Correlation;
}

/// The correlation ids of the running task (both `None` outside any scope).
pub fn current() -> Correlation {
    CORRELATION.try_with(Clone::clone).unwrap_or_default()
}

pub fn current_request_id() -> Option<String> {
    CORRELATION
        .try_with(|c| c.request_id.clone())
        .ok()
        .flatten()
}

pub fn current_connection_id() -> Option<String> {
    CORRELATION
        .try_with(|c| c.connection_id.clone())
        .ok()
        .flatten()
}

/// Run `fut` with `correlation` as the current ids.
pub async fn scope<F: Future>(correlation: Correlation, fut: F) -> F::Output {
    CORRELATION.scope(correlation, fut).await
}

/// Run `fut` with `request_id` set (the connection id is kept).
pub async fn with_request_id<F: Future>(request_id: impl ToString, fut: F) -> F::Output {
    let mut c = current();
    c.request_id = Some(request_id.to_string());
    scope(c, fut).await
}

/// Run `fut` with `connection_id` set (the request id is kept).
pub async fn with_connection_id<F: Future>(connection_id: impl ToString, fut: F) -> F::Output {
    let mut c = current();
    c.connection_id = Some(connection_id.to_string());
    scope(c, fut).await
}

/// Run a synchronous closure with `correlation` as the current ids.
pub fn sync_scope<R>(correlation: Correlation, f: impl FnOnce() -> R) -> R {
    CORRELATION.sync_scope(correlation, f)
}

/// Wrap `fut` so it runs with the caller's current ids (for handing work to another task).
pub fn inherit<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    CORRELATION.scope(current(), fut)
}

/// `tokio::spawn` that carries the current correlation ids into the new task (asyncio semantics).
pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(inherit(fut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scopes_nest_and_reset() {
        assert_eq!(current(), Correlation::default());
        with_connection_id("c1", async {
            assert_eq!(current_connection_id().as_deref(), Some("c1"));
            assert_eq!(current_request_id(), None);
            with_request_id("r1", async {
                assert_eq!(current_request_id().as_deref(), Some("r1"));
                assert_eq!(current_connection_id().as_deref(), Some("c1"));
                let inner = spawn(async { current_request_id() }).await.unwrap();
                assert_eq!(inner.as_deref(), Some("r1"));
                let plain = tokio::spawn(async { current_request_id() }).await.unwrap();
                assert_eq!(plain, None);
            })
            .await;
            assert_eq!(current_request_id(), None);
        })
        .await;
        assert_eq!(current_connection_id(), None);
        let seen = sync_scope(
            Correlation {
                request_id: Some("s".into()),
                connection_id: None,
            },
            current_request_id,
        );
        assert_eq!(seen.as_deref(), Some("s"));
    }
}
