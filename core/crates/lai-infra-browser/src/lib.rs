//! Infrastructure: a sandboxed headless Chromium driven over the DevTools protocol on a pipe.
//!
//! * [`worker`]: the worker process (one Chromium, one isolated browser context per session). The
//!   core binary runs it as the hidden subcommand `lai-core browser-worker <args>` by calling
//!   [`worker::worker_main`].
//! * [`host`]: the core side ([`host::SubprocessBrowserHost`], implementing
//!   [`lai_contracts::components::browser::BrowserWorkerHost`]).
//! * [`page_scripts`]: the JavaScript run in the worker's isolated world.

pub mod cdp;
pub mod downloads;
pub mod host;
pub mod page_scripts;
mod py;
mod sys;
pub mod worker;

pub use host::{
    find_chromium, find_chromium_in, GroupMembers, SubprocessBrowserHost, WorkerCommand,
};
pub use worker::worker_main;
