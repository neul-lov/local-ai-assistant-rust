//! Application layer, part 2 (port of `lai_core.application` agent, tools, browser and browser
//! tools). Depends only on the contracts crate and `lai-application`.

pub mod account_tools;
pub mod agent;
mod args;
pub mod automation_tools;
pub mod browser;
pub mod browser_tools;
pub mod charset;
pub mod chat_tools;
pub mod embedding_handlers;
mod handler_util;
pub mod login_handlers;
pub mod logins;
pub mod phase3_handlers;
pub mod phase4_handlers;
pub mod phase5_handlers;
pub mod phase6_handlers;
pub mod phase7_handlers;
pub mod runtime_handlers;
pub mod scheduler_runner;
pub mod screen_tools;
pub mod tools;
pub mod ui_tools;
mod util;
pub mod web;
pub mod web_handlers;
pub mod web_tools;
