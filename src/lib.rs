//! iODD Drive Tool.
//!
//! [`core`] is image logic with no UI and no `unsafe`. [`platform`] talks to
//! the host filesystem. [`app`] is the Slint controller.

pub mod app;
pub mod cli;
pub mod core;
pub mod platform;

/// Contents of `VERSION.txt`. Release builds override this with
/// `IODD_RELEASE_VERSION` so a shipped tag can be stamped without editing the
/// file that stays at `0.0.0-dev` in git.
pub fn version() -> &'static str {
    option_env!("IODD_RELEASE_VERSION").unwrap_or(include_str!("../VERSION.txt").trim())
}
