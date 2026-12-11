//! End-to-end image creation, detection, and conversion.

use iodd_drive_tool::core::convert::{
    execute_conversion, plan_conversion, ConvertOp, ConvertRequest,
};
use iodd_drive_tool::core::create::{create_blank_image, CreateRequest};
use iodd_drive_tool::core::detect::{
    inspect_bytes, inspect_file, DetectedFormat, IoddRole, PayloadHint, FLOPPY_SIZES,
};
use iodd_drive_tool::core::error::Error;
use iodd_drive_tool::core::limits::{FLOPPY_144_BYTES, MIB};
use iodd_drive_tool::core::validate::ImageKind;
use iodd_drive_tool::core::vhd::{
    bitmap_bytes_for_block, bitmap_sector_present, DiskType, DynamicHeader, VhdFooter,
    DYNAMIC_HEADER_LEN, VHD_FOOTER_LEN,
};
use iodd_drive_tool::platform::extent_report;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

fn quiet(_: iodd_drive_tool::core::Progress) {}

fn not_sparse(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path).unwrap();
        let allocated = meta.blocks().saturating_mul(512);
        assert!(
            allocated + 4096 >= meta.len(),
            "sparse file: allocated {allocated} len {}",
            meta.len()
        );
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[test]
fn creates_floppy_vhd_and_rmd_images() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);

    let floppy = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Floppy,
            virtual_bytes: FLOPPY_144_BYTES,
            directory: dir.path().to_path_buf(),
            stem: "Boot".into(),
            overwrite: false,
        },
        &cancel,
        &mut quiet,
    )
    .unwrap();
    assert_eq!(floppy.file_bytes, FLOPPY_144_BYTES);
    assert_eq!(fs::metadata(&floppy.path).unwrap().len(), FLOPPY_144_BYTES);
    assert!(fs::read(&floppy.path)
        .unwrap()
        .iter()
        .all(|byte| *byte == 0));
    not_sparse(&floppy.path);
    let floppy_report = extent_report(&floppy.path).unwrap();
    assert!(floppy_report.contiguous, "{floppy_report:?}");
    assert_eq!(floppy_report.summary(), "Contiguous (1 extent) ✓");

    for (kind, ext) in [(ImageKind::Hard, "vhd"), (ImageKind::Flash, "rmd")] {
        let outcome = create_blank_image(
            &CreateRequest {
                kind,
                virtual_bytes: MIB,
                directory: dir.path().to_path_buf(),
                stem: format!("disk-{ext}"),
                overwrite: false,
            },
            &cancel,
            &mut quiet,
        )
        .unwrap();
        let bytes = fs::read(&outcome.path).unwrap();
        assert_eq!(bytes.len() as u64, MIB + VHD_FOOTER_LEN as u64);
        assert!(bytes[..MIB as usize].iter().all(|byte| *byte == 0));
        let footer = VhdFooter::parse(bytes[MIB as usize..].try_into().unwrap()).unwrap();
        assert!(footer.checksum_ok);
        assert_eq!(footer.disk_type, DiskType::Fixed);
        assert_eq!(footer.current_size, MIB);
        assert_eq!(footer.data_offset, u64::MAX);
        not_sparse(&outcome.path);
        let inspection = inspect_file(&outcome.path).unwrap();
        assert!(inspection.format.is_fixed_vhd_ok());
        assert_eq!(inspection.payload, PayloadHint::Blank);
        assert_eq!(
            inspection.role,
            if ext == "rmd" {
                IoddRole::RemovableFlash
            } else {
                IoddRole::FixedHardDisk
            }
        );
    }
}

#[test]
fn nine_mib_image_crosses_the_chunk_boundary_and_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let outcome = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: 9 * MIB,
            directory: dir.path().to_path_buf(),
            stem: "wide".into(),
            overwrite: false,
        },
        &cancel,
        &mut quiet,
    )
    .unwrap();
    assert_eq!(fs::metadata(&outcome.path).unwrap().len(), 9 * MIB + 512);

    cancel.store(true, Ordering::Relaxed);
    let err = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "stopped".into(),
            overwrite: false,
        },
        &cancel,
        &mut quiet,
    )
    .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert!(!dir.path().join("stopped.vhd").exists());
    assert!(!dir.path().join("stopped.vhd.partial").exists());
}

#[test]
fn refuses_a_full_folder_then_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..32 {
        fs::write(dir.path().join(format!("item-{index}")), b"x").unwrap();
    }
    let cancel = AtomicBool::new(false);
    let err = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Flash,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "extra".into(),
            overwrite: false,
        },
        &cancel,
        &mut quiet,
    )
    .unwrap_err();
    assert!(err.to_string().contains("32"));

    let first = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "kept".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    );
    // The folder is already full, so a new name is rejected. Overwrite of an
    // existing image is allowed because it does not add an entry.
    assert!(first.is_err());
    fs::write(dir.path().join("kept.vhd"), vec![1u8; 64]).unwrap();
    // 33 entries now. Overwrite still targets an existing name.
    let replaced = create_blank_image(
        &CreateRequest {
            kind: ImageKind::Hard,
            virtual_bytes: MIB,
            directory: dir.path().to_path_buf(),
            stem: "kept".into(),
            overwrite: true,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    assert!(replaced.file_bytes > 64);
}

#[test]
fn raw_fixed_roundtrip_and_instant_rename() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = vec![0u8; MIB as usize];
    raw[..5].copy_from_slice(b"HELLO");
    raw[510] = 0x55;
    raw[511] = 0xAA;
    raw[450] = 0x07;
    let source = dir.path().join("disk.img");
    fs::write(&source, &raw).unwrap();

    let inspection = inspect_file(&source).unwrap();
    assert_eq!(inspection.payload, PayloadHint::Mbr { partitions: 1 });
    let plan = plan_conversion(&inspection, Some(1));
    assert!(plan.options.iter().any(|item| item.op
        == ConvertOp::WriteFixed {
            extension: "vhd".into()
        }));
    assert!(plan.options.iter().any(|item| item.op
        == ConvertOp::WriteFixed {
            extension: "rmd".into()
        }));

    let vhd = execute_conversion(
        &ConvertRequest {
            source: source.clone(),
            op: ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            output_dir: dir.path().to_path_buf(),
            output_stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    assert!(source.exists(), "structural conversion keeps the original");
    let vhd_bytes = fs::read(&vhd.path).unwrap();
    assert_eq!(&vhd_bytes[..5], b"HELLO");
    assert_eq!(vhd_bytes.len(), raw.len() + VHD_FOOTER_LEN);
    not_sparse(&vhd.path);

    let dsk = execute_conversion(
        &ConvertRequest {
            source: vhd.path.clone(),
            op: ConvertOp::WriteRawDsk,
            output_dir: dir.path().to_path_buf(),
            output_stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    assert_eq!(fs::read(&dsk.path).unwrap(), raw);

    let before = fs::read(&vhd.path).unwrap();
    let renamed = execute_conversion(
        &ConvertRequest {
            source: vhd.path.clone(),
            op: ConvertOp::Rename {
                extension: "rmd".into(),
            },
            output_dir: dir.path().to_path_buf(),
            output_stem: "disk".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    assert!(!vhd.path.exists());
    assert_eq!(fs::read(&renamed.path).unwrap(), before);
    assert_eq!(
        inspect_file(&renamed.path).unwrap().role,
        IoddRole::RemovableFlash
    );
}

#[test]
fn dynamic_vhd_expands_byte_for_byte() {
    let bytes = sample_dynamic();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("dynamic.vhd");
    fs::write(&source, &bytes).unwrap();
    let inspection = inspect_file(&source).unwrap();
    assert!(matches!(
        inspection.format,
        DetectedFormat::DynamicVhd { checksum_ok: true }
    ));

    let fixed = execute_conversion(
        &ConvertRequest {
            source: source.clone(),
            op: ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            output_dir: dir.path().to_path_buf(),
            output_stem: "fixed".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    let out = fs::read(&fixed.path).unwrap();
    assert_eq!(out.len(), 8192 + VHD_FOOTER_LEN);
    assert!(out[..512].iter().all(|byte| *byte == 0xAB));
    assert!(out[512..8192].iter().all(|byte| *byte == 0));
    let footer = VhdFooter::parse(out[8192..].try_into().unwrap()).unwrap();
    assert!(footer.checksum_ok);
    assert_eq!(footer.disk_type, DiskType::Fixed);
    assert_eq!(footer.current_size, 8192);
    assert!(source.exists());
}

#[test]
fn detection_matrix_and_blocked_conversions() {
    for (size, _) in FLOPPY_SIZES {
        let image = vec![0u8; *size as usize];
        assert!(
            matches!(
                inspect_bytes(&image, "img").format,
                DetectedFormat::RawFloppy(_)
            ),
            "size {size}"
        );
    }
    let ready = inspect_bytes(&vec![0u8; FLOPPY_144_BYTES as usize], "ima");
    let plan = plan_conversion(&ready, Some(1));
    assert!(plan.options.is_empty());
    assert!(plan.blocked_reason.unwrap().contains("already"));

    let mut corrupt = {
        let mut file = vec![0u8; MIB as usize];
        file.extend_from_slice(&VhdFooter::fixed(MIB, 1, [3; 16]).to_bytes());
        file
    };
    let checksum_at = corrupt.len() - 512 + 64;
    corrupt[checksum_at] ^= 0xff;
    let bad = inspect_bytes(&corrupt, "vhd");
    assert!(plan_conversion(&bad, None)
        .blocked_reason
        .unwrap()
        .contains("checksum"));

    assert!(
        plan_conversion(&inspect_bytes(b"vhdxfile-and-more-bytes!!", "vhdx"), None)
            .blocked_reason
            .unwrap()
            .contains("VHDX")
    );
    assert!(plan_conversion(&inspect_bytes(b"KDMVsparse", "vmdk"), None)
        .blocked_reason
        .unwrap()
        .contains("Sparse"));
    assert!(
        plan_conversion(&inspect_bytes(b"# Disk DescriptorFile\n", "vmdk"), None)
            .blocked_reason
            .unwrap()
            .contains("descriptor")
    );
    assert!(
        plan_conversion(&inspect_bytes(&vec![1u8; 1000], "img"), None)
            .blocked_reason
            .unwrap()
            .contains("512")
    );

    let mut differencing = vec![0u8; 1024];
    let mut footer = VhdFooter::fixed(1024, 1, [4; 16]);
    footer.disk_type = DiskType::Differencing;
    differencing.extend_from_slice(&footer.to_bytes());
    assert!(plan_conversion(&inspect_bytes(&differencing, "vhd"), None)
        .blocked_reason
        .unwrap()
        .contains("parent"));

    let mut renamed = vec![0u8; MIB as usize];
    renamed.extend_from_slice(&VhdFooter::fixed(MIB, 1, [5; 16]).to_bytes());
    let plan = plan_conversion(&inspect_bytes(&renamed, "vmdk"), Some(1));
    assert!(plan
        .options
        .iter()
        .any(|item| matches!(item.op, ConvertOp::Rename { ref extension } if extension == "vhd")));
    assert!(plan
        .options
        .iter()
        .any(|item| matches!(item.op, ConvertOp::Rename { ref extension } if extension == "rmd")));
}

#[test]
fn legacy_511_footer_rewrites_to_a_512_byte_footer_and_raw_dsk() {
    let dir = tempfile::tempdir().unwrap();
    let payload = vec![0x5Au8; 2048];
    let footer = VhdFooter::fixed(2048, 9, [6; 16]).to_bytes();
    let mut file = payload.clone();
    file.extend_from_slice(&footer[..511]);
    let source = dir.path().join("legacy.vhd");
    fs::write(&source, &file).unwrap();
    let inspection = inspect_file(&source).unwrap();
    assert!(matches!(
        inspection.format,
        DetectedFormat::FixedVhd {
            legacy_footer: true,
            checksum_ok: true
        }
    ));

    let vhd = execute_conversion(
        &ConvertRequest {
            source: source.clone(),
            op: ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            output_dir: dir.path().to_path_buf(),
            output_stem: "repaired".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    let repaired = fs::read(&vhd.path).unwrap();
    assert_eq!(repaired.len(), 2048 + 512);
    assert_eq!(&repaired[..2048], payload.as_slice());
    assert!(
        VhdFooter::parse(repaired[2048..].try_into().unwrap())
            .unwrap()
            .checksum_ok
    );

    let dsk = execute_conversion(
        &ConvertRequest {
            source,
            op: ConvertOp::WriteRawDsk,
            output_dir: dir.path().to_path_buf(),
            output_stem: "plain".into(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap();
    assert_eq!(fs::read(dsk.path).unwrap(), payload);
}

/// Two 4096-byte blocks. Block 0 has only sector 0 marked present (MSB bitmap).
fn sample_dynamic() -> Vec<u8> {
    let virtual_size = 8192u64;
    let block_size = 4096u32;
    let mut footer = VhdFooter::fixed(virtual_size, 0x20, [8; 16]);
    footer.disk_type = DiskType::Dynamic;
    footer.data_offset = 512;
    let footer_bytes = footer.to_bytes();

    let header = DynamicHeader {
        data_offset: u64::MAX,
        table_offset: 1536,
        header_version: 0x0001_0000,
        max_table_entries: 2,
        block_size,
        checksum_ok: true,
    }
    .to_bytes();
    assert_eq!(header.len(), DYNAMIC_HEADER_LEN);

    let bitmap_len = bitmap_bytes_for_block(block_size);
    assert_eq!(bitmap_len, 512);
    let mut bitmap = vec![0u8; bitmap_len];
    bitmap[0] = 0x80;
    assert!(bitmap_sector_present(&bitmap, 0));
    assert!(!bitmap_sector_present(&bitmap, 1));

    let mut data = vec![0xFFu8; block_size as usize];
    data[..512].fill(0xAB);

    let mut bat = vec![0u8; 512];
    bat[0..4].copy_from_slice(&4u32.to_be_bytes());
    bat[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());

    let mut file = Vec::new();
    file.extend_from_slice(&footer_bytes);
    file.extend_from_slice(&header);
    file.extend_from_slice(&bat);
    file.extend_from_slice(&bitmap);
    file.extend_from_slice(&data);
    file.extend_from_slice(&footer_bytes);
    file
}
