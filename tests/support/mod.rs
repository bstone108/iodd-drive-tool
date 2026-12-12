//! Image builders used by the format round-trip tests.
//!
//! Everything here is pure Rust so `cargo test` does not need qemu-img.

mod fat;
mod iso;
mod qcow2;
mod vdi;
mod vhdx;
mod vmdk;

pub use fat::{sample_disk, NOTES, README};
pub use iso::{hybrid_iso, sample_iso, sample_udf};
pub use qcow2::{qcow2_disk, qcow2_header, qcow2_zstd_disk, QcowFault};
pub use vdi::{vdi_differencing, vdi_disk};
pub use vhdx::{vhdx_disk, vhdx_with_log, vhdx_with_parent};
pub use vmdk::{
    differencing_descriptor, flat_descriptor, sparse_vmdk, split_descriptor, stream_optimized_vmdk,
};
