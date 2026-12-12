//! Regression suite.
//!
//! Add a future bug as a new `#[test]` named `regression_<topic>_<short_name>`.
//! Build the smallest inputs that reproduced it, call the library, and assert
//! the corrected behavior. Leave the test in place after the fix; it is the
//! lock. Command-line reproductions belong in `scripts/run-test-harness.py`.

use iodd_drive_tool::core::convert::{
    converted_output_bytes, execute_conversion, ConvertOp, ConvertRequest,
};
use iodd_drive_tool::core::create::{
    create_blank_image, create_blank_image_fast, fast_create_choice, fast_zero_ranges, ByteRange,
    CreateRequest, FastCreateChoice, FAST_HEAD_BYTES, FAST_TAIL_BYTES,
};
use iodd_drive_tool::core::detect::inspect_bytes;
use iodd_drive_tool::core::error::Error;
use iodd_drive_tool::core::limits::{FAT_MAX_FILE_BYTES, FLOPPY_144_BYTES, MIB};
use iodd_drive_tool::core::planner::{
    check_placement, is_image_file_name, pin_source_files, plan_contiguous_space, plan_defragment,
    ClearPlan, ClusterBitmap, FileExtent, VolumeFile,
};
use iodd_drive_tool::core::updater::{
    compare_versions, expected_sha256, parse_release_version, sha256_hex, should_auto_update,
    verify_sha256_file, Target, UpdateError, VersionRelation,
};
use iodd_drive_tool::core::validate::{validate_create, CreateForm, ImageKind, VolumeFacts};
use iodd_drive_tool::core::vhd::{VhdFooter, VHD_FOOTER_LEN};
#[cfg(not(windows))]
use iodd_drive_tool::platform::{clear_contiguous_space, clear_for_conversion, ClearStatus};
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

fn extent(vcn: u64, lcn: u64, clusters: u64) -> FileExtent {
    FileExtent { vcn, lcn, clusters }
}

fn placed(id: u64, name: &str, extents: Vec<FileExtent>, movable: bool) -> VolumeFile {
    VolumeFile {
        id,
        name: name.to_string(),
        is_image: is_image_file_name(name),
        extents,
        movable,
    }
}

fn occupy(count: u64, files: &[VolumeFile]) -> ClusterBitmap {
    let mut bitmap = ClusterBitmap::new(count);
    for file in files {
        for extent in &file.extents {
            bitmap.set_used(extent.lcn, extent.clusters);
        }
    }
    bitmap
}

#[test]
fn regression_planner_existing_free_run_needs_no_moves() {
    let files = vec![placed(1, "notes.txt", vec![extent(0, 0, 4)], true)];
    let bitmap = occupy(20, &files);
    match plan_contiguous_space(&bitmap, 4096, 8, &files) {
        ClearPlan::Ready { target_lcn, moves } => {
            assert_eq!(target_lcn, 4);
            assert!(moves.is_empty());
        }
        ClearPlan::UnableToClear { reason, .. } => panic!("{reason}"),
    }
}

#[test]
fn regression_planner_splits_a_blocking_non_image_but_not_an_image() {
    let blocked = vec![
        placed(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
        placed(3, "hiberfil.sys", vec![extent(0, 10, 6)], false),
    ];
    let notes = placed(1, "notes.txt", vec![extent(0, 0, 4)], true);
    let mut files = vec![notes];
    files.extend(blocked.clone());
    let bitmap = occupy(16, &files);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 4, &files) else {
        panic!("non-image should split into the two free runs");
    };
    assert!(moves.len() >= 2);
    let check = check_placement(&bitmap, &files, &moves, 4).unwrap();
    assert!(check.first_adequate_lcn.is_some());

    files[0] = placed(1, "disk.vhd", vec![extent(0, 0, 4)], true);
    let bitmap = occupy(16, &files);
    match plan_contiguous_space(&bitmap, 4096, 4, &files) {
        ClearPlan::UnableToClear {
            reason,
            largest_free_clusters,
            needed_clusters,
        } => {
            assert!(reason.contains("image"), "{reason}");
            assert_eq!(largest_free_clusters, 2);
            assert_eq!(needed_clusters, 4);
        }
        ClearPlan::Ready { moves, .. } => panic!("image was split: {moves:?}"),
    }
}

#[test]
fn regression_planner_moves_an_image_only_as_one_extent() {
    let files = vec![
        placed(1, "disk.VHD", vec![extent(0, 0, 4)], true),
        placed(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
        placed(3, "hiberfil.sys", vec![extent(0, 12, 4)], false),
    ];
    let bitmap = occupy(16, &files);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 6, &files) else {
        panic!("image has a contiguous destination");
    };
    let check = check_placement(&bitmap, &files, &moves, 6).unwrap();
    let image = check.files.iter().find(|file| file.id == 1).unwrap();
    assert_eq!(image.fragments, 1);
    assert_eq!(image.runs, vec![(8, 4)]);
    assert!(check.first_adequate_lcn.is_some());
}

#[test]
fn regression_planner_skips_unmovable_windows_and_keeps_destinations_disjoint() {
    let files = vec![
        placed(1, "pagefile.sys", vec![extent(0, 0, 4)], false),
        placed(2, "notes.txt", vec![extent(0, 4, 3)], true),
        placed(3, "hiberfil.sys", vec![extent(0, 8, 2)], false),
    ];
    let bitmap = occupy(13, &files);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 4, &files) else {
        panic!("movable window should clear");
    };
    assert!(moves.iter().all(|step| step.file_id == 2));
    let check = check_placement(&bitmap, &files, &moves, 4).unwrap();
    assert_eq!(
        check.files.iter().find(|file| file.id == 1).unwrap().runs,
        vec![(0, 4)]
    );

    let files = vec![
        placed(1, "a.txt", vec![extent(0, 0, 3)], true),
        placed(2, "b.txt", vec![extent(0, 3, 3)], true),
        placed(3, "pagefile.sys", vec![extent(0, 6, 3)], false),
        placed(4, "hiberfil.sys", vec![extent(0, 12, 1)], false),
        placed(5, "swapfile.sys", vec![extent(0, 16, 2)], false),
    ];
    let bitmap = occupy(18, &files);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 6, &files) else {
        panic!("two files should both move");
    };
    let mut ranges: Vec<(u64, u64)> = moves
        .iter()
        .map(|step| (step.dest_lcn, step.dest_lcn + step.cluster_count))
        .collect();
    ranges.sort();
    assert_eq!(ranges.len(), 2);
    assert!(ranges[0].1 <= ranges[1].0);
    check_placement(&bitmap, &files, &moves, 6).unwrap();
}

#[test]
fn regression_planner_defrag_never_splits_another_image() {
    let intact = vec![
        placed(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 4, 2)], true),
        placed(2, "other.iso", vec![extent(0, 2, 2)], true),
        placed(3, "pagefile.sys", vec![extent(0, 8, 2)], false),
        placed(4, "hiberfil.sys", vec![extent(0, 12, 2)], false),
    ];
    let bitmap = occupy(16, &intact);
    let ClearPlan::Ready { moves, .. } = plan_defragment(&bitmap, 4096, &intact, 1) else {
        panic!("target can be parked and rebuilt without touching other.iso");
    };
    assert!(moves.iter().all(|step| step.file_id != 2), "{moves:?}");
    let check = check_placement(&bitmap, &intact, &moves, 4).unwrap();
    assert_eq!(
        check
            .files
            .iter()
            .find(|file| file.id == 1)
            .unwrap()
            .fragments,
        1
    );
    assert_eq!(
        check.files.iter().find(|file| file.id == 2).unwrap().runs,
        vec![(2, 2)]
    );

    let blocked = vec![
        placed(1, "disk.vhd", vec![extent(0, 0, 2), extent(2, 6, 2)], true),
        placed(2, "other.iso", vec![extent(0, 2, 4)], true),
        placed(3, "pagefile.sys", vec![extent(0, 10, 2)], false),
        placed(4, "hiberfil.sys", vec![extent(0, 12, 4)], false),
    ];
    let bitmap = occupy(16, &blocked);
    match plan_defragment(&bitmap, 4096, &blocked, 1) {
        ClearPlan::UnableToClear { reason, .. } => assert!(reason.contains("image"), "{reason}"),
        ClearPlan::Ready { moves, .. } => panic!("other image would be split: {moves:?}"),
    }
}

#[test]
fn regression_convert_to_another_folder_keeps_the_source() {
    let source_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let created = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: source_dir.path().to_path_buf(),
            stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let source_bytes = std::fs::read(&created.path).unwrap();

    let converted = execute_conversion(
        &ConvertRequest {
            source: created.path.clone(),
            op: ConvertOp::WriteRawDsk,
            output_dir: dest_dir.path().to_path_buf(),
            output_stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(created.path.exists());
    assert_eq!(std::fs::read(&created.path).unwrap(), source_bytes);
    assert_eq!(converted.path, dest_dir.path().join("disk.dsk"));
    assert!(converted.path.is_file());

    let relabeled = execute_conversion(
        &ConvertRequest {
            source: created.path.clone(),
            op: ConvertOp::Rename {
                extension: "rmd".into(),
            },
            output_dir: dest_dir.path().to_path_buf(),
            output_stem: "copy".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(
        created.path.exists(),
        "relabel into another folder keeps the source"
    );
    assert_eq!(std::fs::read(&created.path).unwrap(), source_bytes);
    assert_eq!(relabeled.path, dest_dir.path().join("copy.rmd"));
    assert_eq!(std::fs::read(&relabeled.path).unwrap(), source_bytes);
}

#[test]
fn regression_fast_ntfs_checkbox_and_zero_regions() {
    assert_eq!(
        fast_create_choice(true, "NTFS", true),
        FastCreateChoice {
            checked: true,
            enabled: false
        }
    );
    assert_eq!(
        fast_create_choice(true, "NTFS", false),
        FastCreateChoice {
            checked: false,
            enabled: true
        }
    );
    assert_eq!(
        fast_create_choice(true, "exFAT", true),
        FastCreateChoice {
            checked: false,
            enabled: false
        }
    );
    assert_eq!(
        fast_create_choice(false, "NTFS", true),
        FastCreateChoice {
            checked: false,
            enabled: false
        }
    );
    let disk = 8 * MIB;
    let ranges = fast_zero_ranges(disk);
    assert_eq!(
        ranges[0],
        ByteRange {
            start: 0,
            len: FAST_HEAD_BYTES
        }
    );
    assert_eq!(
        ranges[1],
        ByteRange {
            start: disk - FAST_TAIL_BYTES,
            len: FAST_TAIL_BYTES
        }
    );
    assert!(ranges.iter().all(|range| range.start + range.len <= disk));

    let dir = tempfile::tempdir().unwrap();
    let outcome = create_blank_image_fast(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "fast".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let bytes = std::fs::read(&outcome.path).unwrap();
    assert!(bytes[..MIB as usize].iter().all(|byte| *byte == 0));
    assert_eq!(&bytes[MIB as usize..MIB as usize + 8], b"conectix");
}

#[test]
fn regression_updater_version_assets_and_checksum() {
    let older = parse_release_version("2026.12.11.99").unwrap();
    let newer = parse_release_version("v2026.12.12.01").unwrap();
    assert!(older < newer);
    assert_eq!(
        compare_versions("2026.12.11.01", newer),
        VersionRelation::UpdateAvailable
    );
    assert_eq!(
        compare_versions("0.0.0-dev", newer),
        VersionRelation::NotARelease
    );
    assert!(!should_auto_update("0.0.0-dev"));
    let version = parse_release_version("2026.12.11.03").unwrap();
    assert_eq!(
        Target::WindowsX64.asset_name(version),
        "iodd-drive-tool-2026.12.11.03-windows-x64.exe"
    );
    assert_eq!(
        Target::LinuxArm64.asset_name(version),
        "iodd-drive-tool-2026.12.11.03-linux-arm64.tar.gz"
    );
    let name = Target::MacosArm64.asset_name(version);
    let hex = "ab".repeat(32);
    let sums = format!("{hex}  ./{name}\n");
    assert_eq!(expected_sha256(&sums, &name).as_deref(), Some(hex.as_str()));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("asset.bin");
    std::fs::write(&path, b"hello").unwrap();
    let err = verify_sha256_file(&path, &sha256_hex(b"hellp")).unwrap_err();
    assert!(matches!(err, UpdateError::Checksum));
    assert!(!path.exists());
}

#[cfg(not(windows))]
#[test]
fn regression_preclear_off_windows_explains_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let status =
        clear_contiguous_space(dir.path(), 4096, &AtomicBool::new(false), &mut |_| {}).unwrap();
    match status {
        ClearStatus::UnableToClear { reason, .. } => {
            assert!(reason.contains("only available on Windows"), "{reason}");
            assert!(reason.contains("when creating"), "{reason}");
            assert!(reason.contains("preallocation"), "{reason}");
        }
        other => panic!("expected the platform limitation, got {other:?}"),
    }
}

#[cfg(not(windows))]
#[test]
fn regression_convert_preclear_off_windows_explains_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.vhd");
    let status = clear_for_conversion(
        dir.path(),
        4096,
        &source,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    match status {
        ClearStatus::UnableToClear { reason, .. } => {
            assert!(reason.contains("only available on Windows"), "{reason}");
            assert!(reason.contains("when converting"), "{reason}");
        }
        other => panic!("expected the platform limitation, got {other:?}"),
    }
}

#[test]
fn regression_convert_preclear_size_matches_the_written_file() {
    let payload = 64 * 1024usize;
    let mut fixed = vec![0u8; payload];
    fixed.extend_from_slice(&VhdFooter::fixed(payload as u64, 1, [7; 16]).to_bytes());
    let fixed_inspection = inspect_bytes(&fixed, "vhd");
    let to_dsk = ConvertOp::WriteRawDsk;
    let to_vhd = ConvertOp::WriteFixed {
        extension: "vhd".into(),
    };
    assert_eq!(
        converted_output_bytes(&fixed_inspection, &to_dsk).unwrap(),
        payload as u64
    );
    assert_eq!(
        converted_output_bytes(&fixed_inspection, &to_vhd).unwrap(),
        fixed.len() as u64
    );
    assert_eq!(
        converted_output_bytes(
            &fixed_inspection,
            &ConvertOp::Rename {
                extension: "rmd".into()
            }
        )
        .unwrap(),
        fixed.len() as u64
    );

    let mut legacy = vec![0u8; payload];
    legacy.extend_from_slice(&VhdFooter::fixed(payload as u64, 2, [8; 16]).to_bytes()[..511]);
    let legacy_inspection = inspect_bytes(&legacy, "vhd");
    assert_eq!(
        converted_output_bytes(&legacy_inspection, &to_vhd).unwrap(),
        payload as u64 + VHD_FOOTER_LEN as u64
    );
    assert_eq!(
        converted_output_bytes(&legacy_inspection, &to_dsk).unwrap(),
        payload as u64
    );
    assert_eq!(
        legacy.len() as u64 + 1,
        payload as u64 + VHD_FOOTER_LEN as u64
    );

    let raw = vec![0u8; payload];
    let raw_inspection = inspect_bytes(&raw, "img");
    assert_eq!(
        converted_output_bytes(&raw_inspection, &to_vhd).unwrap(),
        payload as u64 + VHD_FOOTER_LEN as u64
    );
    assert_eq!(
        converted_output_bytes(&raw_inspection, &ConvertOp::RewriteContiguous).unwrap(),
        payload as u64
    );

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk.vhd");
    std::fs::write(&source, &fixed).unwrap();
    let written = execute_conversion(
        &ConvertRequest {
            source: source.clone(),
            op: ConvertOp::WriteRawDsk,
            output_dir: dir.path().to_path_buf(),
            output_stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let inspection = inspect_bytes(&fixed, "vhd");
    let expected = converted_output_bytes(&inspection, &ConvertOp::WriteRawDsk).unwrap();
    assert_eq!(std::fs::metadata(&written.path).unwrap().len(), expected);
    assert_eq!(
        std::fs::metadata(&source).unwrap().len(),
        fixed.len() as u64
    );
    assert!(!ConvertOp::Rename {
        extension: "rmd".into()
    }
    .writes_new_file(&source, &dir.path().join("disk.rmd")));
    assert!(ConvertOp::WriteRawDsk.writes_new_file(&source, &written.path));
    assert!(ConvertOp::Rename {
        extension: "rmd".into()
    }
    .writes_new_file(&source, &dir.path().join("other").join("disk.rmd")));
}

#[test]
fn regression_convert_preclear_pins_the_source_image() {
    let mut movable = vec![
        placed(1, "source.vhd", vec![extent(0, 0, 4)], true),
        placed(2, "pagefile.sys", vec![extent(0, 6, 2)], false),
        placed(3, "hiberfil.sys", vec![extent(0, 12, 4)], false),
    ];
    let bitmap = occupy(16, &movable);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 6, &movable) else {
        panic!("the source image can move when it is not pinned");
    };
    assert!(
        moves.iter().any(|step| step.file_id == 1),
        "unpinned source should be the file that moves: {moves:?}"
    );

    pin_source_files(&mut movable, &[1]);
    assert!(!movable[0].movable);
    match plan_contiguous_space(&bitmap, 4096, 6, &movable) {
        ClearPlan::UnableToClear { reason, .. } => {
            assert!(
                reason.contains("unmovable") || reason.contains("image") || reason.contains("free"),
                "{reason}"
            );
        }
        ClearPlan::Ready { moves, .. } => {
            panic!("pinned source would still be moved: {moves:?}")
        }
    }

    let mut parked = vec![
        placed(1, "source.vhd", vec![extent(0, 0, 4)], true),
        placed(2, "notes.txt", vec![extent(0, 8, 4)], true),
    ];
    let bitmap = occupy(20, &parked);
    pin_source_files(&mut parked, &[1]);
    let ClearPlan::Ready { moves, .. } = plan_contiguous_space(&bitmap, 4096, 12, &parked) else {
        panic!("a non-image can move while the source image stays put");
    };
    assert!(
        moves.iter().all(|step| step.file_id != 1),
        "source image was moved: {moves:?}"
    );
    assert!(
        moves.iter().any(|step| step.file_id == 2),
        "notes.txt should move out of the window: {moves:?}"
    );
    let check = check_placement(&bitmap, &parked, &moves, 12).unwrap();
    let source = check.files.iter().find(|file| file.id == 1).unwrap();
    assert_eq!(source.fragments, 1);
    assert_eq!(source.runs, vec![(0, 4)]);
    assert!(check.first_adequate_lcn.is_some());
}
