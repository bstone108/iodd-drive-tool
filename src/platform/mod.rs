//! Host filesystem allocation, volume facts, fragment counts, and defrag.
//!
//! The UI never calls operating-system ioctls directly. [`crate::core`] asks
//! this module when a file has to land on disk.

mod alloc;
mod archive;
mod clear;
mod defrag;
mod dialog;
mod fragments;
mod updater;
mod valid_data;
mod volume;

pub use alloc::{replace_file, write_preallocated};
pub use clear::{clear_contiguous_space, clear_for_conversion, ClearStatus};
pub use defrag::{
    consolidate_new_image, make_contiguous, rewrite_contiguous, try_move_new_file_contiguous,
    DefragOutcome,
};
pub use dialog::{pick_folder, FolderPick};
pub use fragments::{extent_report, ExtentReport};
pub use updater::{open_url, stage_release, StageOutcome, StagedUpdate};
pub use valid_data::try_set_valid_data;
pub use volume::{
    elevation, relaunch_elevated, relaunch_elevated_with_args, volume_facts, windows_argument_line,
    Elevation,
};
