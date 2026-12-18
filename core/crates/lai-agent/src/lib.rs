//! Application layer, part 2 (port of `lai_core.application` agent, tools, browser and browser
//! tools). Depends only on the contracts crate and `lai-application`.

pub mod agent;
mod args;
pub mod browser;
pub mod browser_tools;
pub mod tools;
mod util;
