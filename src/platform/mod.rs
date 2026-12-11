//! Host filesystem allocation, volume facts, fragment counts, and defrag.
//!
//! The UI never calls operating-system ioctls directly. [`crate::core`] asks
//! this module when a file has to land on disk.

mod alloc;
mod defrag;
mod fragments;
mod volume;

pub use alloc::{replace_file, write_preallocated};
pub use defrag::{make_contiguous, rewrite_contiguous, DefragOutcome};
pub use fragments::{extent_report, ExtentReport};
pub use volume::{elevation, relaunch_elevated, volume_facts, Elevation};
