//! Registration helpers shared by the phase 3/4 and runtime handler modules.
//!
//! Python's bootstrap registered each bound method with `router.register(RequestType, method)`
//! unless the router already had a handler for that type (tests inject their own). These macros
//! do the same for `Arc<Self>` handler objects whose methods take `(&ClientEnvelope,
//! &RequestContext)` (plain) or `(&ClientEnvelope, &RequestContext, Arc<dyn EventSink>)`
//! (streaming).

/// `register_plain!(router, self_arc, { "type" => method, ... })`
macro_rules! register_plain {
    ($router:expr, $this:expr, { $($ty:literal => $method:ident),* $(,)? }) => {{
        let router: &::lai_application::dispatcher::RequestRouter = $router;
        let registered = router.registered_types();
        $(
            if !registered.contains($ty) {
                let me = ::std::sync::Arc::clone($this);
                router.register($ty, move |request, ctx| {
                    let me = me.clone();
                    async move { me.$method(&request, &ctx).await }
                })?;
            }
        )*
    }};
}

/// `register_streaming!(router, self_arc, { "type" => method, ... })`
macro_rules! register_streaming {
    ($router:expr, $this:expr, { $($ty:literal => $method:ident),* $(,)? }) => {{
        let router: &::lai_application::dispatcher::RequestRouter = $router;
        let registered = router.registered_types();
        $(
            if !registered.contains($ty) {
                let me = ::std::sync::Arc::clone($this);
                router.register_streaming($ty, move |request, ctx, events| {
                    let me = me.clone();
                    async move { me.$method(&request, &ctx, events).await }
                })?;
            }
        )*
    }};
}

pub(crate) use register_plain;
pub(crate) use register_streaming;
