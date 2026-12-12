//! Conversion decisions and the writers that carry them out.
//!
//! Instant renames do not copy bytes. Structural conversions write a new
//! contiguous file and leave the source in place.

use crate::core::copy::{copy_bytes, write_zeros};
use crate::core::detect::{inspect_file, DetectedFormat, Inspection, IoddRole};
use crate::core::error::Error;
use crate::core::limits::{MAX_DISK_BYTES, SECTOR_BYTES};
use crate::core::names::{extension_of, file_name, normalize_stem, validate_stem};
use crate::core::progress::Progress;
use crate::core::qcow2;
use crate::core::vdi;
use crate::core::vhd::{
    bitmap_bytes_for_block, bitmap_sector_present, DynamicHeader, VhdFooter, DYNAMIC_HEADER_LEN,
    VHD_FOOTER_LEN,
};
use crate::core::vhdx;
use crate::core::virtual_disk::{write_decoded, VirtualDisk};
use crate::core::vmdk;
use crate::platform::{
    extent_report, rewrite_contiguous, volume_facts, write_preallocated, ExtentReport,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConvertOp {
    Rename { extension: String },
    WriteFixed { extension: String },
    WriteRawDsk,
    RewriteContiguous,
}

impl ConvertOp {
    pub fn copies_data(&self) -> bool {
        !matches!(self, Self::Rename { .. })
    }

    /// `true` when this operation allocates a new file rather than renaming
    /// the source in place.
    pub fn writes_new_file(&self, source: &Path, destination: &Path) -> bool {
        match self {
            Self::Rename { .. } => !same_directory(source, destination),
            Self::WriteFixed { .. } | Self::WriteRawDsk | Self::RewriteContiguous => true,
        }
    }

    pub fn extension<'a>(&'a self, current: &'a str) -> &'a str {
        match self {
            Self::Rename { extension } | Self::WriteFixed { extension } => extension,
            Self::WriteRawDsk => "dsk",
            Self::RewriteContiguous => current,
        }
    }
}

/// Exact byte length of the file this conversion writes.
///
/// Renames and rewrites keep the source length. Adding a fixed VHD footer
/// grows the file by 512 bytes. Removing one shrinks it by 512, or by 511
/// when the source has a legacy footer.
pub fn converted_output_bytes(inspection: &Inspection, op: &ConvertOp) -> Result<u64, Error> {
    match op {
        ConvertOp::Rename { .. } | ConvertOp::RewriteContiguous => Ok(inspection.file_size),
        ConvertOp::WriteFixed { .. } | ConvertOp::WriteRawDsk => output_size(inspection, op),
    }
}

#[derive(Clone, Debug)]
pub struct PlannedOp {
    pub op: ConvertOp,
    pub title: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct ConversionPlan {
    pub options: Vec<PlannedOp>,
    pub blocked_reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ConvertRequest {
    pub source: PathBuf,
    pub op: ConvertOp,
    pub output_dir: PathBuf,
    pub output_stem: String,
    pub overwrite: bool,
}

#[derive(Clone, Debug)]
pub struct ConvertOutcome {
    pub path: PathBuf,
    pub fragments: Option<ExtentReport>,
    pub fragment_error: Option<String>,
}

pub fn plan_conversion(inspection: &Inspection, extents: Option<u32>) -> ConversionPlan {
    if let Some(reason) = &inspection.decode_error {
        return blocked(reason.clone());
    }
    let mut options = Vec::new();
    let fragmented = extents.is_some_and(|count| count > 1);
    match &inspection.format {
        DetectedFormat::FixedVhd {
            checksum_ok: false, ..
        } => return blocked("The VHD footer checksum is invalid."),
        DetectedFormat::FixedVhd { legacy_footer, .. } => {
            if inspection.notes.iter().any(|note| note.contains("shorter")) {
                return blocked("The file is shorter than the virtual disk plus its VHD footer.");
            }
            plan_fixed(inspection, *legacy_footer, fragmented, &mut options);
        }
        DetectedFormat::DynamicVhd { checksum_ok: false } => {
            return blocked("The dynamic VHD checksum is invalid.");
        }
        DetectedFormat::DynamicVhd { .. } => plan_dynamic(inspection, &mut options),
        DetectedFormat::DifferencingVhd => {
            return blocked(
                "Differencing VHD images need their parent disk, which this tool does not resolve.",
            );
        }
        DetectedFormat::Qcow2 { .. }
        | DetectedFormat::Vhdx { .. }
        | DetectedFormat::SparseVmdk { .. }
        | DetectedFormat::VmdkDescriptor { .. }
        | DetectedFormat::Vdi { .. } => plan_decoded(inspection, &mut options),
        DetectedFormat::Iso9660 { .. } | DetectedFormat::Udf { .. } => {
            plan_optical(inspection, &mut options);
        }
        DetectedFormat::RawFloppy(_) => {
            plan_floppy(inspection, fragmented, &mut options);
            if options.is_empty() {
                return blocked(
                    "This floppy is already an iODD .IMA image, and there is no other compatible label.",
                );
            }
        }
        DetectedFormat::RawDisk => {
            plan_raw(inspection, fragmented, &mut options);
            if options.is_empty() {
                return blocked(
                    "Already a raw .DSK larger than 2040 GiB, so a VHD or RMD is not available.",
                );
            }
        }
        DetectedFormat::Unaligned => {
            return blocked(format!(
                "The file is {} bytes long, which is not a multiple of 512. iODD disk images use 512-byte sectors.",
                inspection.file_size
            ));
        }
        DetectedFormat::Unrecognized => {
            return blocked(
                "This file is not a VHD, VHDX, VMDK, recognized floppy, or 512-byte-aligned raw image.",
            );
        }
    }
    if options.is_empty() {
        return blocked(
            inspection
                .notes
                .first()
                .cloned()
                .unwrap_or_else(|| "No conversion is available for this image.".to_string()),
        );
    }
    ConversionPlan {
        options,
        blocked_reason: None,
    }
}

fn blocked(reason: impl Into<String>) -> ConversionPlan {
    ConversionPlan {
        options: Vec::new(),
        blocked_reason: Some(reason.into()),
    }
}

fn plan_fixed(
    inspection: &Inspection,
    legacy_footer: bool,
    fragmented: bool,
    options: &mut Vec<PlannedOp>,
) {
    let too_big = inspection.virtual_size > MAX_DISK_BYTES;
    if legacy_footer {
        if !too_big {
            options.push(write_fixed(
                "vhd",
                "Write a spec-compliant fixed VHD",
                "Copies the payload and appends a 512-byte footer. The original file is kept.",
            ));
            options.push(write_fixed(
                "rmd",
                "Write a spec-compliant removable image",
                "Copies the payload into a new .rmd with a 512-byte footer. The original file is kept.",
            ));
        }
        options.push(write_dsk(
            "Save the payload as a raw .DSK",
            "Copies the disk bytes without the short footer.",
        ));
        return;
    }
    if too_big {
        options.push(write_dsk(
            "Save as raw .DSK",
            "This disk is larger than 2040 GiB, so a VHD or RMD is not available. The footer is removed into a new file.",
        ));
        return;
    }
    if inspection.extension != "vhd" {
        options.push(rename(
            "vhd",
            if inspection.extension == "rmd" {
                "Relabel as fixed hard disk (.VHD)"
            } else if inspection.extension == "vmdk" {
                "Relabel renamed VHD as hard disk (.VHD)"
            } else {
                "Label as fixed hard disk (.VHD)"
            },
            "Changes the extension only. No data is copied.",
        ));
    }
    if inspection.extension != "rmd" {
        options.push(rename(
            "rmd",
            if inspection.extension == "vhd" {
                "Relabel as removable flash (.RMD)"
            } else if inspection.extension == "vmdk" {
                "Relabel renamed VHD as removable flash (.RMD)"
            } else {
                "Label as removable flash (.RMD)"
            },
            "Changes the extension only. No data is copied.",
        ));
    }
    options.push(write_dsk(
        "Save as raw disk (.DSK)",
        "Writes a new contiguous file without the 512-byte VHD footer. The original is kept.",
    ));
    if fragmented && matches!(inspection.extension.as_str(), "vhd" | "rmd") {
        options.push(rewrite());
    }
}

fn plan_dynamic(inspection: &Inspection, options: &mut Vec<PlannedOp>) {
    if inspection.virtual_size > MAX_DISK_BYTES
        || !inspection.virtual_size.is_multiple_of(SECTOR_BYTES)
    {
        options.push(PlannedOp {
            op: ConvertOp::WriteRawDsk,
            title: "Expand to raw .DSK".to_string(),
            detail: "This dynamic disk is too large for a VHD or RMD. Unused blocks expand to zeros in a new raw file. The original is kept.".to_string(),
        });
        return;
    }
    options.push(write_fixed(
        "vhd",
        "Expand to fixed hard disk (.VHD)",
        "Writes a contiguous fixed VHD. Unused dynamic blocks become zeros. The original is kept.",
    ));
    options.push(write_fixed(
        "rmd",
        "Expand to removable flash (.RMD)",
        "Writes a contiguous fixed VHD with a .rmd name. Unused dynamic blocks become zeros. The original is kept.",
    ));
}

fn plan_floppy(inspection: &Inspection, fragmented: bool, options: &mut Vec<PlannedOp>) {
    if inspection.extension != "ima" {
        options.push(rename(
            "ima",
            "Label as iODD floppy (.IMA)",
            "Changes the extension only. No data is copied.",
        ));
    } else if fragmented {
        options.push(rewrite());
    }
}

fn plan_decoded(inspection: &Inspection, options: &mut Vec<PlannedOp>) {
    if inspection.virtual_size == 0 || !inspection.virtual_size.is_multiple_of(SECTOR_BYTES) {
        return;
    }
    let name = inspection.format.label();
    if inspection.virtual_size > MAX_DISK_BYTES {
        options.push(write_dsk(
            "Save as raw disk (.DSK)",
            format!(
                "{name} is larger than 2040 GiB, so a VHD or RMD is not available. The virtual disk is decoded into a new raw file. The original is kept."
            ),
        ));
        return;
    }
    options.push(write_fixed(
        "vhd",
        "Convert to fixed hard disk (.VHD)",
        format!(
            "Decodes the {name} virtual disk and writes a contiguous fixed VHD. Unallocated space becomes zeros. The original file is kept."
        ),
    ));
    options.push(write_fixed(
        "rmd",
        "Convert to removable flash (.RMD)",
        format!(
            "Decodes the {name} virtual disk and writes a contiguous fixed VHD with a .rmd name. Unallocated space becomes zeros. The original file is kept."
        ),
    ));
    options.push(write_dsk(
        "Save as raw disk (.DSK)",
        format!(
            "Decodes the {name} virtual disk into a contiguous raw .DSK. The original file is kept."
        ),
    ));
}

fn plan_optical(inspection: &Inspection, options: &mut Vec<PlannedOp>) {
    if inspection.virtual_size == 0 || !inspection.virtual_size.is_multiple_of(SECTOR_BYTES) {
        return;
    }
    let note = "iODD already mounts this file as an optical disc. This copies the disc sectors into a new disk image and does not extract files. The original is kept.";
    if inspection.virtual_size > MAX_DISK_BYTES {
        options.push(write_dsk(
            "Copy disc sectors to raw .DSK",
            format!("{note} A VHD or RMD is not available above 2040 GiB."),
        ));
        return;
    }
    options.push(write_fixed(
        "vhd",
        "Copy disc sectors to fixed hard disk (.VHD)",
        note,
    ));
    options.push(write_fixed(
        "rmd",
        "Copy disc sectors to removable flash (.RMD)",
        note,
    ));
    options.push(write_dsk("Copy disc sectors to raw .DSK", note));
}

fn plan_raw(inspection: &Inspection, fragmented: bool, options: &mut Vec<PlannedOp>) {
    if inspection.virtual_size > MAX_DISK_BYTES {
        if inspection.extension != "dsk" {
            options.push(rename(
                "dsk",
                "Label as raw .DSK",
                "This image is larger than 2040 GiB, so a VHD or RMD is not available. The extension change does not copy data.",
            ));
        }
        return;
    }
    options.push(write_fixed(
        "vhd",
        "Convert to fixed hard disk (.VHD)",
        "Copies the raw bytes and appends a 512-byte VHD footer in a new contiguous file.",
    ));
    options.push(write_fixed(
        "rmd",
        "Convert to removable flash (.RMD)",
        "Copies the raw bytes and appends a 512-byte VHD footer in a new contiguous .rmd file.",
    ));
    if fragmented && inspection.role == IoddRole::RawDisk {
        options.push(rewrite());
    }
}

fn rename(extension: &str, title: &str, detail: &str) -> PlannedOp {
    PlannedOp {
        op: ConvertOp::Rename {
            extension: extension.to_string(),
        },
        title: title.to_string(),
        detail: detail.to_string(),
    }
}

fn write_fixed(extension: &str, title: &str, detail: impl Into<String>) -> PlannedOp {
    PlannedOp {
        op: ConvertOp::WriteFixed {
            extension: extension.to_string(),
        },
        title: title.to_string(),
        detail: detail.into(),
    }
}

fn write_dsk(title: &str, detail: impl Into<String>) -> PlannedOp {
    PlannedOp {
        op: ConvertOp::WriteRawDsk,
        title: title.to_string(),
        detail: detail.into(),
    }
}

fn rewrite() -> PlannedOp {
    PlannedOp {
        op: ConvertOp::RewriteContiguous,
        title: "Rewrite contiguous".to_string(),
        detail: "Replaces the file with a verified contiguous copy after the new bytes match. The original stays until that check passes.".to_string(),
    }
}

pub fn execute_conversion<F: FnMut(Progress) + ?Sized>(
    request: &ConvertRequest,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ConvertOutcome, Error> {
    let inspection = inspect_file(&request.source)?;
    let extents = extent_report(&request.source)
        .ok()
        .map(|report| report.extents);
    let plan = plan_conversion(&inspection, extents);
    if !plan.options.iter().any(|item| item.op == request.op) {
        return Err(Error::invalid(plan.blocked_reason.unwrap_or_else(|| {
            "That conversion is not available for this image.".to_string()
        })));
    }
    if let ConvertOp::RewriteContiguous = &request.op {
        return rewrite_into(request, &inspection, cancel, progress);
    }

    let stem = normalize_stem(&request.output_stem);
    validate_stem(&stem).map_err(Error::invalid)?;
    let extension = request.op.extension(&inspection.extension).to_string();
    let file_name = file_name(&stem, &extension);
    let destination = request.output_dir.join(&file_name);
    if destination == request.source {
        if let ConvertOp::Rename { .. } = &request.op {
            return finish_existing(&destination, false);
        }
        return Err(Error::invalid(
            "Choose a different file name. Structural conversion does not overwrite the original.",
        ));
    }
    if let ConvertOp::Rename { .. } = &request.op {
        return rename_file(&request.source, &destination, request.overwrite);
    }

    let file_bytes = output_size(&inspection, &request.op)?;
    let facts = volume_facts(&request.output_dir, &destination)?;
    if facts.destination_exists && !request.overwrite {
        return Err(Error::AlreadyExists(destination));
    }
    if !facts.exists {
        return Err(Error::invalid("Choose an output folder that exists."));
    }
    if file_bytes > facts.free_bytes {
        return Err(Error::invalid(
            "The converted image is larger than the free space on this volume.",
        ));
    }
    if crate::core::validate::is_fat(&facts.filesystem)
        && file_bytes >= crate::core::limits::FAT_MAX_FILE_BYTES
    {
        return Err(Error::invalid(
            "This file is 4 GiB or larger, and FAT32 cannot store it.",
        ));
    }

    let source = request.source.clone();
    let op = request.op.clone();
    let written = write_preallocated(
        &request.output_dir,
        &file_name,
        file_bytes,
        request.overwrite,
        cancel,
        progress,
        |file, progress| {
            write_structural(
                &source,
                &inspection,
                &op,
                file,
                file_bytes,
                cancel,
                progress,
            )
        },
    )?;
    finish_existing(&written, true)
}

fn finish_existing(path: &Path, slide_new_file: bool) -> Result<ConvertOutcome, Error> {
    if slide_new_file {
        crate::platform::try_move_new_file_contiguous(path);
    }
    let (fragments, fragment_error) = match extent_report(path) {
        Ok(report) => (Some(report), None),
        Err(err) => (None, Some(err.to_string())),
    };
    Ok(ConvertOutcome {
        path: path.to_path_buf(),
        fragments,
        fragment_error,
    })
}

fn rename_file(
    source: &Path,
    destination: &Path,
    overwrite: bool,
) -> Result<ConvertOutcome, Error> {
    if destination.exists() && !overwrite {
        return Err(Error::AlreadyExists(destination.to_path_buf()));
    }
    if same_directory(source, destination) {
        crate::platform::replace_file(source, destination)?;
        return finish_existing(destination, false);
    }
    // A different folder gets a copy. The source file stays where it is.
    ensure_destination_dir(destination)?;
    std::fs::copy(source, destination)?;
    finish_existing(destination, true)
}

fn rewrite_into<F: FnMut(Progress) + ?Sized>(
    request: &ConvertRequest,
    inspection: &crate::core::detect::Inspection,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ConvertOutcome, Error> {
    let stem = normalize_stem(&request.output_stem);
    validate_stem(&stem).map_err(Error::invalid)?;
    let extension = request.op.extension(&inspection.extension).to_string();
    let destination = request.output_dir.join(file_name(&stem, &extension));
    if destination == request.source {
        rewrite_contiguous(&request.source, cancel, progress)?;
        return finish_existing(&request.source, true);
    }
    if destination.exists() && !request.overwrite {
        return Err(Error::AlreadyExists(destination));
    }
    ensure_destination_dir(&destination)?;
    std::fs::copy(&request.source, &destination)?;
    rewrite_contiguous(&destination, cancel, progress)?;
    finish_existing(&destination, true)
}

fn same_directory(source: &Path, destination: &Path) -> bool {
    match (source.parent(), destination.parent()) {
        (Some(source_dir), Some(dest_dir)) => source_dir == dest_dir,
        _ => false,
    }
}

fn ensure_destination_dir(destination: &Path) -> Result<(), Error> {
    match destination.parent() {
        Some(dir) if dir.is_dir() => Ok(()),
        _ => Err(Error::invalid("Choose a destination folder that exists.")),
    }
}

fn output_size(inspection: &Inspection, op: &ConvertOp) -> Result<u64, Error> {
    match (&inspection.format, op) {
        (DetectedFormat::RawDisk, ConvertOp::WriteFixed { .. }) => {
            Ok(inspection.virtual_size + VHD_FOOTER_LEN as u64)
        }
        (DetectedFormat::FixedVhd { legacy_footer, .. }, ConvertOp::WriteFixed { .. }) => {
            let footer = if *legacy_footer { 511 } else { 512 };
            Ok(inspection.file_size - footer as u64 + VHD_FOOTER_LEN as u64)
        }
        (DetectedFormat::DynamicVhd { .. }, ConvertOp::WriteFixed { .. }) => {
            Ok(inspection.virtual_size + VHD_FOOTER_LEN as u64)
        }
        (DetectedFormat::FixedVhd { legacy_footer, .. }, ConvertOp::WriteRawDsk) => {
            let footer = if *legacy_footer { 511 } else { 512 };
            Ok(inspection.file_size - footer as u64)
        }
        (DetectedFormat::DynamicVhd { .. }, ConvertOp::WriteRawDsk) => Ok(inspection.virtual_size),
        (format, ConvertOp::WriteFixed { .. }) if decoded_size(format) => {
            Ok(inspection.virtual_size + VHD_FOOTER_LEN as u64)
        }
        (format, ConvertOp::WriteRawDsk) if decoded_size(format) => Ok(inspection.virtual_size),
        _ => Err(Error::invalid(
            "That conversion does not write a new image.",
        )),
    }
}

fn decoded_size(format: &DetectedFormat) -> bool {
    matches!(
        format,
        DetectedFormat::Qcow2 { readable: true, .. }
            | DetectedFormat::Vhdx { readable: true, .. }
            | DetectedFormat::SparseVmdk { readable: true, .. }
            | DetectedFormat::VmdkDescriptor { readable: true }
            | DetectedFormat::Vdi { readable: true, .. }
            | DetectedFormat::Iso9660 { .. }
            | DetectedFormat::Udf { .. }
    )
}

fn write_structural<F: FnMut(Progress) + ?Sized>(
    source: &Path,
    inspection: &Inspection,
    op: &ConvertOp,
    output: &mut File,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    match (&inspection.format, op) {
        (DetectedFormat::DynamicVhd { .. }, ConvertOp::WriteFixed { .. }) => expand_dynamic(
            source, inspection, output, true, file_bytes, cancel, progress,
        ),
        (DetectedFormat::DynamicVhd { .. }, ConvertOp::WriteRawDsk) => expand_dynamic(
            source, inspection, output, false, file_bytes, cancel, progress,
        ),
        (DetectedFormat::RawDisk, ConvertOp::WriteFixed { .. }) => copy_then_footer(
            source,
            inspection.virtual_size,
            output,
            file_bytes,
            cancel,
            progress,
        ),
        (
            DetectedFormat::Iso9660 { .. } | DetectedFormat::Udf { .. },
            ConvertOp::WriteFixed { .. },
        ) => copy_then_footer(
            source,
            inspection.virtual_size,
            output,
            file_bytes,
            cancel,
            progress,
        ),
        (DetectedFormat::Iso9660 { .. } | DetectedFormat::Udf { .. }, ConvertOp::WriteRawDsk) => {
            let mut input = File::open(source)?;
            copy_bytes(
                &mut input,
                output,
                inspection.virtual_size,
                0,
                file_bytes,
                "Copying disc sectors",
                cancel,
                progress,
            )
        }
        (
            DetectedFormat::Qcow2 { readable: true, .. }
            | DetectedFormat::Vhdx { readable: true, .. }
            | DetectedFormat::SparseVmdk { readable: true, .. }
            | DetectedFormat::VmdkDescriptor { readable: true }
            | DetectedFormat::Vdi { readable: true, .. },
            ConvertOp::WriteFixed { .. },
        ) => write_container(
            source,
            &inspection.format,
            output,
            true,
            file_bytes,
            cancel,
            progress,
        ),
        (
            DetectedFormat::Qcow2 { readable: true, .. }
            | DetectedFormat::Vhdx { readable: true, .. }
            | DetectedFormat::SparseVmdk { readable: true, .. }
            | DetectedFormat::VmdkDescriptor { readable: true }
            | DetectedFormat::Vdi { readable: true, .. },
            ConvertOp::WriteRawDsk,
        ) => write_container(
            source,
            &inspection.format,
            output,
            false,
            file_bytes,
            cancel,
            progress,
        ),
        (DetectedFormat::FixedVhd { legacy_footer, .. }, ConvertOp::WriteFixed { .. }) => {
            let payload = inspection.file_size - if *legacy_footer { 511 } else { 512 };
            copy_then_footer(source, payload, output, file_bytes, cancel, progress)
        }
        (DetectedFormat::FixedVhd { legacy_footer, .. }, ConvertOp::WriteRawDsk) => {
            let payload = inspection.file_size - if *legacy_footer { 511 } else { 512 };
            let mut input = File::open(source)?;
            copy_bytes(
                &mut input,
                output,
                payload,
                0,
                file_bytes,
                "Copying payload",
                cancel,
                progress,
            )
        }
        _ => Err(Error::invalid(
            "That conversion does not write a new image.",
        )),
    }
}

fn write_container<F: FnMut(Progress) + ?Sized>(
    source: &Path,
    format: &DetectedFormat,
    output: &mut File,
    with_footer: bool,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let mut disk = open_container(source, format)?;
    write_decoded(
        &mut *disk,
        output,
        with_footer,
        file_bytes,
        cancel,
        progress,
    )
}

fn open_container(path: &Path, format: &DetectedFormat) -> Result<Box<dyn VirtualDisk>, Error> {
    match format {
        DetectedFormat::Qcow2 { .. } => Ok(Box::new(qcow2::open(path)?)),
        DetectedFormat::SparseVmdk { .. } | DetectedFormat::VmdkDescriptor { .. } => {
            Ok(Box::new(vmdk::open(path)?))
        }
        DetectedFormat::Vdi { .. } => Ok(Box::new(vdi::open(path)?)),
        DetectedFormat::Vhdx { .. } => Ok(Box::new(vhdx::open(path)?)),
        _ => Err(Error::invalid(
            "That conversion does not decode a virtual disk.",
        )),
    }
}

fn copy_then_footer<F: FnMut(Progress) + ?Sized>(
    source: &Path,
    payload: u64,
    output: &mut File,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let mut input = File::open(source)?;
    copy_bytes(
        &mut input,
        output,
        payload,
        0,
        file_bytes,
        "Copying image",
        cancel,
        progress,
    )?;
    let footer = VhdFooter::fixed_now(payload).to_bytes();
    output.write_all(&footer)?;
    progress(Progress::new(file_bytes, file_bytes, "Writing VHD footer"));
    Ok(())
}

fn expand_dynamic<F: FnMut(Progress) + ?Sized>(
    source: &Path,
    inspection: &Inspection,
    output: &mut File,
    with_footer: bool,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let footer = inspection
        .footer
        .clone()
        .ok_or_else(|| Error::invalid("Dynamic VHD is missing its footer."))?;
    let mut input = File::open(source)?;
    let file_len = input.metadata()?.len();
    if footer.data_offset.saturating_add(DYNAMIC_HEADER_LEN as u64) > file_len {
        return Err(Error::invalid("Dynamic VHD header is truncated."));
    }
    input.seek(SeekFrom::Start(footer.data_offset))?;
    let mut header_bytes = [0u8; DYNAMIC_HEADER_LEN];
    input.read_exact(&mut header_bytes)?;
    let header = DynamicHeader::parse(&header_bytes)?;
    if !header.checksum_ok || !footer.checksum_ok {
        return Err(Error::invalid("Dynamic VHD checksum is invalid."));
    }
    validate_dynamic_geometry(&header, footer.current_size)?;
    let bat = read_bat(&mut input, &header, file_len)?;
    let block_size = u64::from(header.block_size);
    let bitmap_len = bitmap_bytes_for_block(header.block_size) as u64;
    let sectors_per_block = block_size / SECTOR_BYTES;
    let mut written = 0u64;
    let payload = footer.current_size;
    for (index, entry) in bat.iter().enumerate() {
        if written >= payload {
            break;
        }
        let chunk = block_size.min(payload - written);
        if *entry == 0xFFFF_FFFF {
            write_zeros(
                output,
                chunk,
                written,
                file_bytes,
                "Expanding unused blocks",
                cancel,
                progress,
            )?;
        } else {
            write_dynamic_block(
                &mut input,
                output,
                *entry,
                bitmap_len,
                sectors_per_block as usize,
                chunk,
                file_len,
                written,
                file_bytes,
                cancel,
                progress,
            )?;
        }
        written += chunk;
        let _ = index;
    }
    if written != payload {
        return Err(Error::invalid(
            "Dynamic VHD block table does not cover the virtual disk.",
        ));
    }
    if with_footer {
        output.write_all(&VhdFooter::fixed_now(payload).to_bytes())?;
        progress(Progress::new(file_bytes, file_bytes, "Writing VHD footer"));
    }
    Ok(())
}

fn validate_dynamic_geometry(header: &DynamicHeader, virtual_size: u64) -> Result<(), Error> {
    if header.block_size < 512
        || !header.block_size.is_power_of_two()
        || header.block_size > 16 * 1024 * 1024
    {
        return Err(Error::unsupported(
            "This dynamic VHD uses a block size this tool does not expand.",
        ));
    }
    let blocks = virtual_size.div_ceil(u64::from(header.block_size));
    if u64::from(header.max_table_entries) < blocks || header.max_table_entries > 4_000_000 {
        return Err(Error::invalid(
            "Dynamic VHD block allocation table does not match the disk size.",
        ));
    }
    Ok(())
}

fn read_bat(file: &mut File, header: &DynamicHeader, file_len: u64) -> Result<Vec<u32>, Error> {
    let bytes = u64::from(header.max_table_entries).saturating_mul(4);
    if header.table_offset.saturating_add(bytes) > file_len {
        return Err(Error::invalid("Dynamic VHD block table is truncated."));
    }
    file.seek(SeekFrom::Start(header.table_offset))?;
    let mut raw = vec![0u8; bytes as usize];
    file.read_exact(&mut raw)?;
    let mut bat = Vec::with_capacity(header.max_table_entries as usize);
    let (chunks, _) = raw.as_chunks::<4>();
    for chunk in chunks {
        bat.push(u32::from_be_bytes(*chunk));
    }
    Ok(bat)
}

#[allow(clippy::too_many_arguments)]
fn write_dynamic_block<F: FnMut(Progress) + ?Sized>(
    input: &mut File,
    output: &mut File,
    entry: u32,
    bitmap_len: u64,
    sectors_per_block: usize,
    chunk: u64,
    file_len: u64,
    written: u64,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let block_at = u64::from(entry).saturating_mul(SECTOR_BYTES);
    if block_at.saturating_add(bitmap_len).saturating_add(chunk) > file_len {
        return Err(Error::invalid("Dynamic VHD block is truncated."));
    }
    input.seek(SeekFrom::Start(block_at))?;
    let mut bitmap = vec![0u8; bitmap_len as usize];
    input.read_exact(&mut bitmap)?;
    let sectors = (chunk / SECTOR_BYTES) as usize;
    let mut data = vec![0u8; chunk as usize];
    input.read_exact(&mut data)?;
    for sector in 0..sectors.min(sectors_per_block) {
        if !bitmap_sector_present(&bitmap, sector) {
            let start = sector * SECTOR_BYTES as usize;
            data[start..start + SECTOR_BYTES as usize].fill(0);
        }
    }
    // Write in chunk-sized pieces so cancellation and progress stay responsive.
    let mut offset = 0usize;
    while offset < data.len() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let end = (offset + crate::core::limits::CHUNK_BYTES).min(data.len());
        output.write_all(&data[offset..end])?;
        offset = end;
        progress(Progress::new(
            written + offset as u64,
            file_bytes,
            "Expanding dynamic disk",
        ));
    }
    Ok(())
}

pub fn default_output_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string())
}

pub fn source_extension(path: &Path) -> String {
    extension_of(path)
}
