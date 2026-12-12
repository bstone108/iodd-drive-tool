//! Image size, VHD layout, detection, conversion, and contiguous-space planning.
//!
//! This module does not know about Slint. Host-specific allocation and
//! fragmentation live in [`crate::platform`] and are called from the create,
//! convert, and defrag paths.

#![forbid(unsafe_code)]

pub mod convert;
pub mod convert_form;
pub mod copy;
pub mod create;
pub mod detect;
pub mod error;
pub mod iso;
pub mod limits;
pub mod names;
pub mod planner;
pub mod progress;
pub mod qcow2;
pub mod size;
pub mod updater;
pub mod validate;
pub mod vdi;
pub mod vhd;
pub mod vhdx;
pub mod virtual_disk;
pub mod vmdk;

pub use convert::{execute_conversion, plan_conversion, ConvertOp, ConvertRequest, PlannedOp};
pub use create::{create_blank_image, CreateOutcome, CreateRequest};
pub use detect::{inspect_bytes, inspect_file, Inspection};
pub use error::Error;
pub use progress::Progress;
pub use size::{format_bytes, format_bytes_short, parse_size, ParsedSize, SizeError};
pub use validate::{validate_create, CreateForm, Validation, VolumeFacts};
pub use vhd::{DiskType, Geometry, VhdFooter, VHD_FOOTER_LEN};
