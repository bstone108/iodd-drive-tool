//! Detection and decode-and-convert coverage for container disk images.
//!
//! Builders live in `support` and do not call qemu-img.

#[path = "support/mod.rs"]
mod support;

use iodd_drive_tool::core::convert::{
    converted_output_bytes, execute_conversion, plan_conversion, ConvertOp, ConvertRequest,
};
use iodd_drive_tool::core::detect::{inspect_bytes, inspect_file, DetectedFormat, PayloadHint};
use iodd_drive_tool::core::vhd::{DiskType, VhdFooter, VHD_FOOTER_LEN};
use iodd_drive_tool::platform::extent_report;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use support::{
    differencing_descriptor, flat_descriptor, hybrid_iso, qcow2_disk, qcow2_header,
    qcow2_zstd_disk, sample_disk, sample_iso, sample_udf, sparse_vmdk, split_descriptor,
    stream_optimized_vmdk, vdi_differencing, vdi_disk, vhdx_disk, vhdx_with_log, vhdx_with_parent,
    QcowFault, NOTES, README,
};

fn quiet(_: iodd_drive_tool::core::Progress) {}

fn convert(dir: &Path, source: &Path, op: ConvertOp, stem: &str) -> PathBuf {
    execute_conversion(
        &ConvertRequest {
            source: source.to_path_buf(),
            op,
            output_dir: dir.to_path_buf(),
            output_stem: stem.to_string(),
            overwrite: false,
        },
        &AtomicBool::new(false),
        &mut quiet,
    )
    .unwrap()
    .path
}

fn assert_vhd(path: &Path, payload: &[u8]) {
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len(), payload.len() + VHD_FOOTER_LEN);
    assert_eq!(&bytes[..payload.len()], payload);
    let footer = VhdFooter::parse(bytes[payload.len()..].try_into().unwrap()).unwrap();
    assert!(footer.checksum_ok);
    assert_eq!(footer.disk_type, DiskType::Fixed);
    assert_eq!(footer.current_size, payload.len() as u64);
    assert!(payload.windows(README.len()).any(|window| window == README));
    assert!(payload.windows(NOTES.len()).any(|window| window == NOTES));
    let report = extent_report(path).unwrap();
    assert!(report.contiguous, "{report:?}");
}

fn assert_blocked(bytes: &[u8], extension: &str, needle: &str) {
    let inspection = inspect_bytes(bytes, extension);
    assert!(
        !matches!(inspection.format, DetectedFormat::RawDisk),
        "container was treated as a raw disk: {}",
        inspection.format.label()
    );
    let reason = plan_conversion(&inspection, None)
        .blocked_reason
        .expect("conversion should be blocked");
    assert!(
        reason
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "reason {reason:?} does not mention {needle}"
    );
}

#[test]
fn qcow2_v3_round_trip_preserves_the_fat_filesystem() {
    let disk = sample_disk();
    let image = qcow2_disk(3, &disk);
    assert!(
        image.len() < disk.len(),
        "the container should be smaller than the virtual disk"
    );
    let inspection = inspect_bytes(&image, "qcow2");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Qcow2 {
            version: 3,
            readable: true
        }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    assert_ne!(inspection.file_size, inspection.virtual_size);
    let plan = plan_conversion(&inspection, Some(1));
    assert!(plan.blocked_reason.is_none(), "{plan:?}");
    let vhd_op = ConvertOp::WriteFixed {
        extension: "vhd".into(),
    };
    assert_eq!(
        converted_output_bytes(&inspection, &vhd_op).unwrap(),
        disk.len() as u64 + VHD_FOOTER_LEN as u64
    );

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk.qcow2");
    fs::write(&source, &image).unwrap();
    let before = fs::read(&source).unwrap();
    let vhd = convert(dir.path(), &source, vhd_op, "from-qcow");
    let rmd = convert(
        dir.path(),
        &source,
        ConvertOp::WriteFixed {
            extension: "rmd".into(),
        },
        "from-qcow-rmd",
    );
    let dsk = convert(dir.path(), &source, ConvertOp::WriteRawDsk, "from-qcow-dsk");
    assert_eq!(fs::read(&source).unwrap(), before);
    assert_vhd(&vhd, &disk);
    assert_vhd(&rmd, &disk);
    assert_eq!(fs::read(dsk).unwrap(), disk);
}

#[test]
fn qcow2_v2_and_zstd_decode_to_the_guest_bytes() {
    let disk = sample_disk();
    let v2 = qcow2_disk(2, &disk);
    let inspection = inspect_bytes(&v2, "img");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Qcow2 {
            version: 2,
            readable: true
        }
    ));
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("v2.qcow2");
    fs::write(&source, &v2).unwrap();
    let dsk = convert(dir.path(), &source, ConvertOp::WriteRawDsk, "v2");
    assert_eq!(fs::read(dsk).unwrap(), disk);

    let (image, raw) = qcow2_zstd_disk();
    let inspection = inspect_bytes(&image, "qcow2");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Qcow2 {
            version: 3,
            readable: true
        }
    ));
    assert_eq!(inspection.virtual_size, raw.len() as u64);
    let source = dir.path().join("zstd.qcow2");
    fs::write(&source, &image).unwrap();
    let dsk = convert(dir.path(), &source, ConvertOp::WriteRawDsk, "zstd");
    assert_eq!(fs::read(dsk).unwrap(), raw);
}

#[test]
fn unsupported_qcow2_is_not_wrapped_as_a_raw_disk() {
    for (fault, needle) in [
        (QcowFault::Encrypted, "encrypt"),
        (QcowFault::BackingFile, "backing"),
        (QcowFault::ExternalData, "external"),
        (QcowFault::ExtendedL2, "extended"),
    ] {
        let image = qcow2_header(fault);
        let inspection = inspect_bytes(&image, "qcow2");
        assert!(matches!(
            inspection.format,
            DetectedFormat::Qcow2 {
                readable: false,
                ..
            }
        ));
        assert_eq!(inspection.virtual_size, 32_768);
        assert_blocked(&image, "qcow2", needle);
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bad.qcow2");
        fs::write(&source, &image).unwrap();
        let err = execute_conversion(
            &ConvertRequest {
                source: source.clone(),
                op: ConvertOp::WriteFixed {
                    extension: "vhd".into(),
                },
                output_dir: dir.path().to_path_buf(),
                output_stem: "wrapped".into(),
                overwrite: false,
            },
            &AtomicBool::new(false),
            &mut quiet,
        )
        .unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains(needle),
            "{err}"
        );
        assert!(!dir.path().join("wrapped.vhd").exists());
        assert_eq!(fs::read(&source).unwrap(), image);
    }
}

#[test]
fn vmdk_sparse_flat_and_stream_optimized_round_trip() {
    let disk = sample_disk();
    let dir = tempfile::tempdir().unwrap();

    let sparse = sparse_vmdk(&disk);
    let inspection = inspect_bytes(&sparse, "vmdk");
    assert!(matches!(
        inspection.format,
        DetectedFormat::SparseVmdk {
            compressed: false,
            readable: true
        }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    let source = dir.path().join("sparse.vmdk");
    fs::write(&source, &sparse).unwrap();
    let before = fs::read(&source).unwrap();
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            "sparse",
        ),
        &disk,
    );
    assert_eq!(fs::read(&source).unwrap(), before);

    let stream = stream_optimized_vmdk(&disk);
    let inspection = inspect_bytes(&stream, "vmdk");
    assert!(matches!(
        inspection.format,
        DetectedFormat::SparseVmdk {
            compressed: true,
            readable: true
        }
    ));
    let source = dir.path().join("stream.vmdk");
    fs::write(&source, &stream).unwrap();
    assert_eq!(
        fs::read(convert(
            dir.path(),
            &source,
            ConvertOp::WriteRawDsk,
            "stream"
        ))
        .unwrap(),
        disk
    );

    let (descriptor, flat) = flat_descriptor(&disk, "flat-data.vmdk");
    fs::write(dir.path().join("flat-data.vmdk"), &flat).unwrap();
    let source = dir.path().join("flat.vmdk");
    fs::write(&source, &descriptor).unwrap();
    let inspection = inspect_file(&source).unwrap();
    assert!(matches!(
        inspection.format,
        DetectedFormat::VmdkDescriptor { readable: true }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "rmd".into(),
            },
            "flat",
        ),
        &disk,
    );
}

#[test]
fn unsupported_vmdk_variants_are_rejected() {
    assert_blocked(b"COWD legacy image!!", "vmdk", "COWD");
    assert_blocked(&split_descriptor(), "vmdk", "multiple");
    assert_blocked(&differencing_descriptor(), "vmdk", "parent");
    assert_blocked(b"KDMVsparse", "vmdk", "Sparse");
}

#[test]
fn vdi_round_trip_and_differencing_error() {
    let disk = sample_disk();
    let image = vdi_disk(&disk);
    let inspection = inspect_bytes(&image, "vdi");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Vdi {
            fixed: false,
            readable: true
        }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk.vdi");
    fs::write(&source, &image).unwrap();
    let before = fs::read(&source).unwrap();
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            "vdi",
        ),
        &disk,
    );
    assert_eq!(fs::read(&source).unwrap(), before);

    let diff = vdi_differencing(&disk);
    let inspection = inspect_bytes(&diff, "vdi");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Vdi {
            readable: false,
            ..
        }
    ));
    assert_blocked(&diff, "vdi", "parent");
}

#[test]
fn vhdx_round_trip_and_unsupported_variants() {
    let disk = sample_disk();
    let image = vhdx_disk(&disk);
    let inspection = inspect_bytes(&image, "vhdx");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Vhdx {
            fixed: false,
            readable: true
        }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk.vhdx");
    fs::write(&source, &image).unwrap();
    let before = fs::read(&source).unwrap();
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            "vhdx",
        ),
        &disk,
    );
    assert_eq!(fs::read(&source).unwrap(), before);
    assert_blocked(&vhdx_with_parent(&disk), "vhdx", "parent");
    assert_blocked(&vhdx_with_log(&disk), "vhdx", "log");
    assert_blocked(b"vhdxfile-and-more-bytes!!", "vhdx", "VHDX");
}

#[test]
fn dynamic_vhd_preserves_a_fat_filesystem() {
    let disk = sample_disk();
    let image = dynamic_vhd(&disk);
    let inspection = inspect_bytes(&image, "vhd");
    assert!(matches!(
        inspection.format,
        DetectedFormat::DynamicVhd { checksum_ok: true }
    ));
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("dynamic.vhd");
    fs::write(&source, &image).unwrap();
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            "expanded",
        ),
        &disk,
    );
    assert!(source.exists());
}

#[test]
fn raw_img_and_iso_images_are_identified_and_convertible() {
    let disk = sample_disk();
    let inspection = inspect_bytes(&disk, "img");
    assert!(matches!(inspection.format, DetectedFormat::RawDisk));
    assert_eq!(inspection.payload, PayloadHint::Fat12);
    assert_eq!(inspection.virtual_size, disk.len() as u64);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk.img");
    fs::write(&source, &disk).unwrap();
    assert_vhd(
        &convert(
            dir.path(),
            &source,
            ConvertOp::WriteFixed {
                extension: "vhd".into(),
            },
            "img",
        ),
        &disk,
    );

    let iso = sample_iso("IODD DISC");
    let inspection = inspect_bytes(&iso, "iso");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Iso9660 { hybrid: false, .. }
    ));
    assert!(inspection.format.label().contains("IODD DISC"));
    assert_eq!(inspection.payload, PayloadHint::Iso9660);
    assert_eq!(inspection.virtual_size, iso.len() as u64);
    let source = dir.path().join("disc.iso");
    fs::write(&source, &iso).unwrap();
    let vhd = convert(
        dir.path(),
        &source,
        ConvertOp::WriteFixed {
            extension: "vhd".into(),
        },
        "disc",
    );
    let bytes = fs::read(&vhd).unwrap();
    assert_eq!(&bytes[..iso.len()], iso.as_slice());
    assert_eq!(
        VhdFooter::parse(bytes[iso.len()..].try_into().unwrap())
            .unwrap()
            .current_size,
        iso.len() as u64
    );
    assert_eq!(fs::read(&source).unwrap(), iso);

    let udf = sample_udf();
    let inspection = inspect_bytes(&udf, "iso");
    assert!(matches!(inspection.format, DetectedFormat::Udf { .. }));
    assert_eq!(inspection.payload, PayloadHint::Udf);

    let hybrid = hybrid_iso();
    let inspection = inspect_bytes(&hybrid, "iso");
    assert!(matches!(
        inspection.format,
        DetectedFormat::Iso9660 { hybrid: true, .. }
    ));
    assert!(inspection.format.label().contains("HYBRID"));
    assert_eq!(inspection.payload, PayloadHint::Mbr { partitions: 1 });
}

fn dynamic_vhd(disk: &[u8]) -> Vec<u8> {
    use iodd_drive_tool::core::vhd::{
        bitmap_bytes_for_block, DynamicHeader, VhdFooter, DYNAMIC_HEADER_LEN,
    };
    let virtual_size = disk.len() as u64;
    let block_size = virtual_size as u32;
    let mut footer = VhdFooter::fixed(virtual_size, 0x20, [9; 16]);
    footer.disk_type = DiskType::Dynamic;
    footer.data_offset = 512;
    let footer_bytes = footer.to_bytes();
    let header = DynamicHeader {
        data_offset: u64::MAX,
        table_offset: 512 + DYNAMIC_HEADER_LEN as u64,
        header_version: 0x0001_0000,
        max_table_entries: 1,
        block_size,
        checksum_ok: true,
    }
    .to_bytes();
    let bitmap_len = bitmap_bytes_for_block(block_size);
    let sectors = disk.len() / 512;
    let mut bitmap = vec![0u8; bitmap_len];
    for sector in 0..sectors {
        bitmap[sector / 8] |= 1 << (7 - (sector % 8));
    }
    let mut bat = vec![0u8; 512];
    let bitmap_sector = (512 + DYNAMIC_HEADER_LEN + 512) / 512;
    bat[0..4].copy_from_slice(&(bitmap_sector as u32).to_be_bytes());
    let mut file = Vec::new();
    file.extend_from_slice(&footer_bytes);
    file.extend_from_slice(&header);
    file.extend_from_slice(&bat);
    file.extend_from_slice(&bitmap);
    file.extend_from_slice(disk);
    file.extend_from_slice(&footer_bytes);
    file
}
