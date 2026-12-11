//! Regression suite.
//!
//! Add a future bug as a new `#[test]` named `regression_<topic>_<short_name>`.
//! Build the smallest inputs that reproduced it, call the library, and assert
//! the corrected behavior. Leave the test in place after the fix; it is the
//! lock. Command-line reproductions belong in `scripts/run-test-harness.py`.

use iodd_drive_tool::core::create::{create_blank_image, CreateRequest};
use iodd_drive_tool::core::error::Error;
use iodd_drive_tool::core::limits::{FAT_MAX_FILE_BYTES, FLOPPY_144_BYTES, MIB};
use iodd_drive_tool::core::validate::{validate_create, CreateForm, ImageKind, VolumeFacts};
use std::sync::atomic::AtomicBool;

#[test]
fn regression_cancel_removes_the_partial_image() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(true);
    let err = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "stopped".into(),
            overwrite: false,
        },
        &cancel,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert!(!dir.path().join("stopped.vhd").exists());
    assert!(!dir.path().join("stopped.vhd.partial").exists());
}

#[test]
fn regression_fat32_rejects_a_four_gib_image_before_writing() {
    let form = CreateForm {
        kind: ImageKind::Hard,
        size_text: "4 GiB".into(),
        directory: "/tmp".into(),
        stem: "too-big".into(),
    };
    let volume = VolumeFacts {
        exists: true,
        free_bytes: 100 * FAT_MAX_FILE_BYTES,
        filesystem: "FAT32".into(),
        entries: 1,
        destination_exists: false,
        destination_is_dir: false,
    };
    let result = validate_create(&form, Some(&volume));
    assert!(!result.ok);
    assert!(result.message.contains("FAT32"));
    assert!(result.file_bytes >= FAT_MAX_FILE_BYTES);
}

#[test]
fn regression_floppy_create_is_exactly_one_point_four_four_megabytes() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Floppy,
            virtual_bytes: FLOPPY_144_BYTES,
            directory: dir.path().to_path_buf(),
            stem: "boot".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(outcome.file_bytes, 1_474_560);
    assert_eq!(std::fs::metadata(&outcome.path).unwrap().len(), 1_474_560);
}
