//! Identify an image from its bytes, not from its extension.

use crate::core::error::Error;
use crate::core::iso::{self, OpticalKind};
use crate::core::limits::SECTOR_BYTES;
use crate::core::names::extension_of;
use crate::core::qcow2;
use crate::core::vdi;
use crate::core::vhd::{find_footer, DiskType, DynamicHeader, VhdFooter, DYNAMIC_HEADER_LEN};
use crate::core::vhdx;
use crate::core::vmdk::{self, VmdkClass};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

/// Standard raw floppy sizes, including the two common DMF layouts.
pub const FLOPPY_SIZES: &[(u64, &str)] = &[
    (163_840, "160 KiB"),
    (184_320, "180 KiB"),
    (327_680, "320 KiB"),
    (368_640, "360 KiB"),
    (737_280, "720 KiB"),
    (1_228_800, "1.2 MiB"),
    (1_474_560, "1.44 MiB"),
    (1_720_320, "DMF 1024"),
    (1_763_328, "DMF 2048"),
    (2_949_120, "2.88 MiB"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloppyKind {
    Named(&'static str),
}

impl FloppyKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Named(name) => name,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetectedFormat {
    FixedVhd {
        checksum_ok: bool,
        legacy_footer: bool,
    },
    DynamicVhd {
        checksum_ok: bool,
    },
    DifferencingVhd,
    Qcow2 {
        version: u32,
        readable: bool,
    },
    Vhdx {
        fixed: bool,
        readable: bool,
    },
    SparseVmdk {
        compressed: bool,
        readable: bool,
    },
    VmdkDescriptor {
        readable: bool,
    },
    Vdi {
        fixed: bool,
        readable: bool,
    },
    Iso9660 {
        hybrid: bool,
        label: String,
    },
    Udf {
        label: String,
    },
    RawFloppy(FloppyKind),
    RawDisk,
    Unaligned,
    Unrecognized,
}

impl DetectedFormat {
    pub fn label(&self) -> String {
        match self {
            Self::FixedVhd {
                checksum_ok: false, ..
            } => "Fixed VHD (checksum failed)".to_string(),
            Self::FixedVhd {
                legacy_footer: true,
                ..
            } => "Fixed VHD (legacy 511-byte footer)".to_string(),
            Self::FixedVhd { .. } => "Fixed VHD".to_string(),
            Self::DynamicVhd { checksum_ok: false } => "Dynamic VHD (checksum failed)".to_string(),
            Self::DynamicVhd { .. } => "Dynamic VHD".to_string(),
            Self::DifferencingVhd => "Differencing VHD".to_string(),
            Self::Qcow2 { version, .. } => format!("QCOW2 v{version}"),
            Self::Vhdx { fixed: true, .. } => "Fixed VHDX".to_string(),
            Self::Vhdx { .. } => "Dynamic VHDX".to_string(),
            Self::SparseVmdk {
                compressed: true, ..
            } => "Stream-optimized VMDK".to_string(),
            Self::SparseVmdk { .. } => "Sparse VMDK".to_string(),
            Self::VmdkDescriptor { .. } => "VMDK descriptor".to_string(),
            Self::Vdi { fixed: true, .. } => "Fixed VDI".to_string(),
            Self::Vdi { .. } => "Dynamic VDI".to_string(),
            Self::Iso9660 { hybrid, label } => optical_label(*hybrid, "ISO 9660", label),
            Self::Udf { label } => optical_label(false, "UDF", label),
            Self::RawFloppy(kind) => format!("Raw floppy ({})", kind.label()),
            Self::RawDisk => "Raw disk image".to_string(),
            Self::Unaligned => "Unaligned image".to_string(),
            Self::Unrecognized => "Unrecognized".to_string(),
        }
    }

    pub fn is_fixed_vhd_ok(&self) -> bool {
        matches!(
            self,
            Self::FixedVhd {
                checksum_ok: true,
                ..
            }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadHint {
    Blank,
    BlankSampled,
    Mbr { partitions: usize },
    Gpt,
    Ntfs,
    Exfat,
    Fat12,
    Fat16,
    Fat32,
    Iso9660,
    Udf,
    IsoAndUdf,
    Unknown,
}

impl PayloadHint {
    pub fn label(self) -> &'static str {
        match self {
            Self::Blank => "Blank",
            Self::BlankSampled => "Blank (sampled)",
            Self::Mbr { partitions: 0 } => "MBR (empty partition table)",
            Self::Mbr { .. } => "MBR",
            Self::Gpt => "GPT",
            Self::Ntfs => "NTFS",
            Self::Exfat => "exFAT",
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::Iso9660 => "ISO 9660",
            Self::Udf => "UDF",
            Self::IsoAndUdf => "ISO 9660 and UDF",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoddRole {
    RemovableFlash,
    FixedHardDisk,
    Floppy,
    RawDisk,
    NotLabeled,
}

impl IoddRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::RemovableFlash => "Removable flash (.RMD)",
            Self::FixedHardDisk => "Fixed hard disk (.VHD)",
            Self::Floppy => "Floppy (.IMA)",
            Self::RawDisk => "Raw disk (.DSK)",
            Self::NotLabeled => "Not an iODD label",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Inspection {
    pub file_name: String,
    pub extension: String,
    pub file_size: u64,
    pub virtual_size: u64,
    pub format: DetectedFormat,
    pub payload: PayloadHint,
    pub role: IoddRole,
    pub footer: Option<VhdFooter>,
    pub notes: Vec<String>,
    /// Set when the file is a known container that cannot be decoded.
    pub decode_error: Option<String>,
}

pub fn inspect_file(path: &Path) -> Result<Inspection, Error> {
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();
    let extension = extension_of(path);
    let head = read_prefix(&mut file, file_size, 8192)?;
    let tail = read_suffix(&mut file, file_size, 1024)?;
    if let Some(mut inspection) =
        container_inspection(&mut file, file_size, &extension, &head, &tail, Some(path))?
    {
        inspection.file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(inspection);
    }
    let mut inspection = inspect_parts(&head, &tail, file_size, extension);
    inspection.file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if needs_payload_scan(&inspection.format) {
        inspection.payload = scan_payload(&mut file, &inspection)?;
    }
    Ok(inspection)
}

pub fn inspect_bytes(bytes: &[u8], extension: &str) -> Inspection {
    let head_len = bytes.len().min(8192);
    let tail_len = bytes.len().min(1024);
    let extension = extension.to_ascii_lowercase();
    let head = &bytes[..head_len];
    let tail = &bytes[bytes.len() - tail_len..];
    let mut cursor = Cursor::new(bytes);
    if let Ok(Some(inspection)) = container_inspection(
        &mut cursor,
        bytes.len() as u64,
        &extension,
        head,
        tail,
        None,
    ) {
        return inspection;
    }
    let mut inspection = inspect_parts(head, tail, bytes.len() as u64, extension);
    if matches!(inspection.format, DetectedFormat::DynamicVhd { .. }) {
        if let Some(footer) = inspection.footer.clone() {
            if let Some(hint) = dynamic_hint_from_bytes(bytes, &footer) {
                inspection.payload = hint;
            }
        }
    } else if matches!(
        inspection.format,
        DetectedFormat::RawDisk | DetectedFormat::RawFloppy(_) | DetectedFormat::FixedVhd { .. }
    ) {
        let payload = payload_slice(bytes, &inspection);
        let (hint, _) = classify_payload_bytes(payload, payload.len() as u64);
        inspection.payload = hint;
    }
    inspection
}

fn optical_label(hybrid: bool, kind: &str, label: &str) -> String {
    let prefix = if hybrid {
        format!("Hybrid {kind}")
    } else {
        kind.to_string()
    };
    if label.is_empty() {
        prefix
    } else {
        format!("{prefix} \"{label}\"")
    }
}

fn fallback_decode_error(format: &DetectedFormat) -> Option<String> {
    match format {
        DetectedFormat::Vhdx {
            readable: false, ..
        } => Some("This VHDX header is truncated and cannot be converted.".to_string()),
        DetectedFormat::SparseVmdk {
            readable: false, ..
        } => Some("This Sparse VMDK header is truncated and cannot be converted.".to_string()),
        DetectedFormat::VmdkDescriptor { readable: false } => {
            Some("This VMDK descriptor does not list a supported disk extent.".to_string())
        }
        _ => None,
    }
}

fn container_inspection<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
    extension: &str,
    head: &[u8],
    tail: &[u8],
    path: Option<&Path>,
) -> Result<Option<Inspection>, Error> {
    let footer_source = if file_size <= head.len() as u64 {
        head
    } else {
        tail
    };
    if find_footer(footer_source).is_some() {
        return Ok(None);
    }
    if let Some(probe) = qcow2::identify(reader, file_size)? {
        let payload = if probe.prefix.is_empty() {
            PayloadHint::Unknown
        } else {
            payload_hint(&probe.prefix, probe.virtual_size)
        };
        return Ok(Some(container_record(
            extension,
            file_size,
            DetectedFormat::Qcow2 {
                version: probe.version,
                readable: probe.readable,
            },
            probe.virtual_size,
            payload,
            probe.notes,
            probe.error,
        )));
    }
    if let Some(probe) = vhdx::identify(reader, file_size)? {
        let payload = if probe.prefix.is_empty() {
            PayloadHint::Unknown
        } else {
            payload_hint(&probe.prefix, probe.virtual_size)
        };
        return Ok(Some(container_record(
            extension,
            file_size,
            DetectedFormat::Vhdx {
                fixed: probe.fixed,
                readable: probe.readable,
            },
            probe.virtual_size,
            payload,
            Vec::new(),
            probe.error,
        )));
    }
    if let Some(probe) = vmdk::identify(reader, file_size, path)? {
        let (format, notes) = match probe.class {
            VmdkClass::Sparse { compressed } => (
                DetectedFormat::SparseVmdk {
                    compressed,
                    readable: probe.readable,
                },
                Vec::new(),
            ),
            VmdkClass::Descriptor => (
                DetectedFormat::VmdkDescriptor {
                    readable: probe.readable,
                },
                Vec::new(),
            ),
            VmdkClass::Cowd => (
                DetectedFormat::SparseVmdk {
                    compressed: false,
                    readable: false,
                },
                Vec::new(),
            ),
        };
        let payload = if probe.prefix.is_empty() {
            PayloadHint::Unknown
        } else {
            payload_hint(&probe.prefix, probe.virtual_size)
        };
        return Ok(Some(container_record(
            extension,
            file_size,
            format,
            probe.virtual_size,
            payload,
            notes,
            probe.error,
        )));
    }
    if let Some(probe) = vdi::identify(reader, file_size)? {
        let payload = if probe.prefix.is_empty() {
            PayloadHint::Unknown
        } else {
            payload_hint(&probe.prefix, probe.virtual_size)
        };
        return Ok(Some(container_record(
            extension,
            file_size,
            DetectedFormat::Vdi {
                fixed: probe.fixed,
                readable: probe.readable,
            },
            probe.virtual_size,
            payload,
            Vec::new(),
            probe.error,
        )));
    }
    if let Some(probe) = iso::identify(reader, file_size)? {
        let payload = optical_payload(probe.kind, probe.hybrid, &probe.prefix);
        let format = match probe.kind {
            OpticalKind::Udf => DetectedFormat::Udf { label: probe.label },
            OpticalKind::Iso9660 | OpticalKind::Both => DetectedFormat::Iso9660 {
                hybrid: probe.hybrid,
                label: probe.label,
            },
        };
        let mut notes = vec![
            "iODD mounts an .iso file directly as an optical disc. Converting copies those disc sectors into a disk image and does not extract files.".to_string(),
        ];
        if matches!(probe.kind, OpticalKind::Both) {
            notes.push("This image contains both ISO 9660 and UDF volume descriptors.".to_string());
        }
        return Ok(Some(container_record(
            extension,
            file_size,
            format,
            probe.file_size,
            payload,
            notes,
            probe.error,
        )));
    }
    Ok(None)
}

fn optical_payload(kind: OpticalKind, hybrid: bool, prefix: &[u8]) -> PayloadHint {
    if hybrid {
        let hint = payload_hint(prefix, prefix.len() as u64);
        if !matches!(
            hint,
            PayloadHint::Blank | PayloadHint::BlankSampled | PayloadHint::Unknown
        ) {
            return hint;
        }
    }
    match kind {
        OpticalKind::Iso9660 => PayloadHint::Iso9660,
        OpticalKind::Udf => PayloadHint::Udf,
        OpticalKind::Both => PayloadHint::IsoAndUdf,
    }
}

fn payload_hint(bytes: &[u8], virtual_size: u64) -> PayloadHint {
    classify_payload_bytes(bytes, virtual_size).0
}

fn container_record(
    extension: &str,
    file_size: u64,
    format: DetectedFormat,
    virtual_size: u64,
    payload: PayloadHint,
    notes: Vec<String>,
    decode_error: Option<String>,
) -> Inspection {
    let role = role_for(&format, extension);
    Inspection {
        file_name: String::new(),
        extension: extension.to_string(),
        file_size,
        virtual_size,
        format,
        payload,
        role,
        footer: None,
        notes,
        decode_error,
    }
}

fn inspect_parts(head: &[u8], tail: &[u8], file_size: u64, extension: String) -> Inspection {
    let mut notes = Vec::new();
    // `head` is the whole file when it fit in the prefix read. Otherwise the
    // footer lives in `tail`, which is the end of the file.
    let footer_source = if file_size <= head.len() as u64 {
        head
    } else {
        tail
    };
    let found = find_footer(footer_source);
    let (format, virtual_size, footer) = if let Some((footer, footer_len)) = found {
        classify_vhd(footer, footer_len, file_size, &mut notes)
    } else if head.starts_with(b"vhdxfile") {
        (
            DetectedFormat::Vhdx {
                fixed: false,
                readable: false,
            },
            file_size,
            None,
        )
    } else if head.starts_with(b"KDMV") || head.starts_with(b"COWD") {
        (
            DetectedFormat::SparseVmdk {
                compressed: false,
                readable: false,
            },
            file_size,
            None,
        )
    } else if head.starts_with(b"# Disk DescriptorFile") {
        (
            DetectedFormat::VmdkDescriptor { readable: false },
            file_size,
            None,
        )
    } else if let Some(kind) = floppy_kind(file_size, head) {
        (DetectedFormat::RawFloppy(kind), file_size, None)
    } else if file_size > 0 && file_size.is_multiple_of(SECTOR_BYTES) {
        (DetectedFormat::RawDisk, file_size, None)
    } else if file_size > 0 {
        (DetectedFormat::Unaligned, file_size, None)
    } else {
        (DetectedFormat::Unrecognized, 0, None)
    };

    let role = role_for(&format, &extension);
    let decode_error = fallback_decode_error(&format);
    Inspection {
        file_name: String::new(),
        extension,
        file_size,
        virtual_size,
        format,
        payload: PayloadHint::Unknown,
        role,
        footer,
        notes,
        decode_error,
    }
}

fn classify_vhd(
    footer: VhdFooter,
    footer_len: usize,
    file_size: u64,
    notes: &mut Vec<String>,
) -> (DetectedFormat, u64, Option<VhdFooter>) {
    let virtual_size = footer.current_size;
    if file_size < virtual_size.saturating_add(footer_len as u64)
        && footer.disk_type == DiskType::Fixed
    {
        notes.push("File is shorter than the virtual disk plus its VHD footer.".to_string());
    }
    let format = match footer.disk_type {
        DiskType::Fixed => DetectedFormat::FixedVhd {
            checksum_ok: footer.checksum_ok,
            legacy_footer: footer.legacy_511,
        },
        DiskType::Dynamic => DetectedFormat::DynamicVhd {
            checksum_ok: footer.checksum_ok,
        },
        DiskType::Differencing => DetectedFormat::DifferencingVhd,
        other => {
            notes.push(format!("VHD disk type is {}.", other.label()));
            DetectedFormat::Unrecognized
        }
    };
    (format, virtual_size, Some(footer))
}

fn role_for(format: &DetectedFormat, extension: &str) -> IoddRole {
    match (format, extension) {
        (
            DetectedFormat::FixedVhd {
                checksum_ok: true,
                legacy_footer: false,
            },
            "rmd",
        ) => IoddRole::RemovableFlash,
        (
            DetectedFormat::FixedVhd {
                checksum_ok: true,
                legacy_footer: false,
            },
            "vhd",
        ) => IoddRole::FixedHardDisk,
        (DetectedFormat::RawFloppy(_), "ima") => IoddRole::Floppy,
        (DetectedFormat::RawDisk, "dsk") => IoddRole::RawDisk,
        _ => IoddRole::NotLabeled,
    }
}

fn floppy_kind(file_size: u64, head: &[u8]) -> Option<FloppyKind> {
    let name = FLOPPY_SIZES
        .iter()
        .find(|(size, _)| *size == file_size)
        .map(|(_, name)| *name)?;
    let sector = if head.len() >= 512 {
        &head[..512]
    } else {
        head
    };
    if sector.iter().all(|byte| *byte == 0) || looks_like_bpb(sector) {
        Some(FloppyKind::Named(name))
    } else {
        None
    }
}

fn looks_like_bpb(sector: &[u8]) -> bool {
    if sector.len() < 512 {
        return false;
    }
    if sector[0] != 0xEB && sector[0] != 0xE9 {
        return false;
    }
    let bytes_per_sector = u16::from_le_bytes([sector[11], sector[12]]);
    matches!(bytes_per_sector, 128 | 256 | 512 | 1024 | 2048 | 4096)
}

fn needs_payload_scan(format: &DetectedFormat) -> bool {
    matches!(
        format,
        DetectedFormat::FixedVhd { .. }
            | DetectedFormat::DynamicVhd { .. }
            | DetectedFormat::RawDisk
            | DetectedFormat::RawFloppy(_)
    )
}

fn scan_payload(file: &mut File, inspection: &Inspection) -> Result<PayloadHint, Error> {
    let payload_len = match &inspection.format {
        DetectedFormat::FixedVhd { legacy_footer, .. } => {
            let footer = if *legacy_footer { 511 } else { 512 };
            inspection.file_size.saturating_sub(footer as u64)
        }
        DetectedFormat::DynamicVhd { .. } => inspection.virtual_size,
        _ => inspection.file_size,
    };
    if matches!(inspection.format, DetectedFormat::DynamicVhd { .. }) {
        if let Some(footer) = &inspection.footer {
            if let Some(hint) = dynamic_sector0(file, footer)? {
                return Ok(hint);
            }
        }
    }
    let sample_len = payload_len.min(1024 * 1024);
    if sample_len == 0 {
        return Ok(PayloadHint::Blank);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut sample = vec![0u8; sample_len as usize];
    file.read_exact(&mut sample)?;
    let (hint, blank) = classify_payload_bytes(&sample, payload_len);
    if blank && payload_len > sample_len {
        let tail_len = payload_len.min(64 * 1024);
        let tail_at = payload_len - tail_len;
        file.seek(SeekFrom::Start(tail_at))?;
        let mut tail = vec![0u8; tail_len as usize];
        file.read_exact(&mut tail)?;
        if tail.iter().all(|byte| *byte == 0) {
            return Ok(PayloadHint::BlankSampled);
        }
        return Ok(PayloadHint::Unknown);
    }
    Ok(hint)
}

fn payload_slice<'a>(bytes: &'a [u8], inspection: &Inspection) -> &'a [u8] {
    match inspection.format {
        DetectedFormat::FixedVhd {
            legacy_footer: true,
            ..
        } if bytes.len() >= 511 => &bytes[..bytes.len() - 511],
        DetectedFormat::FixedVhd { .. } if bytes.len() >= 512 => &bytes[..bytes.len() - 512],
        _ => bytes,
    }
}

fn classify_payload_bytes(payload: &[u8], payload_len: u64) -> (PayloadHint, bool) {
    if payload.is_empty() || payload.iter().all(|byte| *byte == 0) {
        let full = payload_len <= payload.len() as u64;
        return (
            if full {
                PayloadHint::Blank
            } else {
                PayloadHint::BlankSampled
            },
            true,
        );
    }
    let sector = if payload.len() >= 512 {
        &payload[..512]
    } else {
        return (PayloadHint::Unknown, false);
    };
    if let Some(hint) = filesystem_hint(sector, payload) {
        return (hint, false);
    }
    (PayloadHint::Unknown, false)
}

fn filesystem_hint(sector: &[u8], payload: &[u8]) -> Option<PayloadHint> {
    if sector.len() < 512 {
        return None;
    }
    let oem = &sector[3..11];
    if oem == b"NTFS    " {
        return Some(PayloadHint::Ntfs);
    }
    if oem == b"EXFAT   " {
        return Some(PayloadHint::Exfat);
    }
    if let Some(fat) = fat_kind(sector) {
        return Some(fat);
    }
    let signature = sector[510] == 0x55 && sector[511] == 0xAA;
    if !signature {
        return None;
    }
    let partitions = partition_types(sector);
    if partitions.first() == Some(&0xEE)
        && payload.len() >= 520
        && &payload[512..520] == b"EFI PART"
    {
        return Some(PayloadHint::Gpt);
    }
    let used = partitions.iter().filter(|kind| **kind != 0).count();
    Some(PayloadHint::Mbr { partitions: used })
}

fn partition_types(sector: &[u8]) -> [u8; 4] {
    let mut types = [0u8; 4];
    for (index, slot) in types.iter_mut().enumerate() {
        *slot = sector[446 + index * 16 + 4];
    }
    types
}

fn fat_kind(sector: &[u8]) -> Option<PayloadHint> {
    if sector.len() < 90 {
        return None;
    }
    if &sector[82..90] == b"FAT32   " {
        return Some(PayloadHint::Fat32);
    }
    if &sector[54..62] == b"FAT16   " {
        return Some(PayloadHint::Fat16);
    }
    if &sector[54..62] == b"FAT12   " {
        return Some(PayloadHint::Fat12);
    }
    if &sector[54..62] == b"FAT     " {
        return Some(fat_from_clusters(sector));
    }
    None
}

fn fat_from_clusters(sector: &[u8]) -> PayloadHint {
    let bytes_per_sector = u16::from_le_bytes([sector[11], sector[12]]) as u64;
    let reserved = u16::from_le_bytes([sector[14], sector[15]]) as u64;
    let fats = u64::from(sector[16]);
    let root_entries = u16::from_le_bytes([sector[17], sector[18]]) as u64;
    let total_16 = u16::from_le_bytes([sector[19], sector[20]]) as u64;
    let fat_16 = u16::from_le_bytes([sector[22], sector[23]]) as u64;
    let total_32 = u32::from_le_bytes(sector[32..36].try_into().unwrap_or([0; 4])) as u64;
    let fat_32 = u32::from_le_bytes(sector[36..40].try_into().unwrap_or([0; 4])) as u64;
    if bytes_per_sector == 0 || fats == 0 {
        return PayloadHint::Unknown;
    }
    let sectors_per_cluster = u64::from(sector[13]).max(1);
    let root_sectors = (root_entries * 32).div_ceil(bytes_per_sector);
    let fat_size = if fat_16 != 0 { fat_16 } else { fat_32 };
    let total = if total_16 != 0 { total_16 } else { total_32 };
    let data = total.saturating_sub(reserved + fats * fat_size + root_sectors);
    let clusters = data / sectors_per_cluster;
    if clusters < 4085 {
        PayloadHint::Fat12
    } else if clusters < 65525 {
        PayloadHint::Fat16
    } else {
        PayloadHint::Fat32
    }
}

fn dynamic_hint_from_bytes(bytes: &[u8], footer: &VhdFooter) -> Option<PayloadHint> {
    if footer.data_offset == u64::MAX {
        return None;
    }
    let header_at = usize::try_from(footer.data_offset).ok()?;
    let header_end = header_at.checked_add(DYNAMIC_HEADER_LEN)?;
    if header_end > bytes.len() {
        return None;
    }
    let header = DynamicHeader::parse(bytes[header_at..header_end].try_into().ok()?).ok()?;
    if header.max_table_entries == 0 {
        return Some(PayloadHint::Blank);
    }
    let table_at = usize::try_from(header.table_offset).ok()?;
    if table_at.checked_add(4)? > bytes.len() {
        return Some(PayloadHint::Blank);
    }
    let bat = u32::from_be_bytes(bytes[table_at..table_at + 4].try_into().ok()?);
    if bat == 0xFFFF_FFFF {
        return Some(PayloadHint::Blank);
    }
    let bitmap = crate::core::vhd::bitmap_bytes_for_block(header.block_size);
    let data_at = usize::try_from(u64::from(bat) * SECTOR_BYTES).ok()? + bitmap;
    let data_end = data_at.checked_add(512)?;
    if data_end > bytes.len() {
        return None;
    }
    Some(classify_payload_bytes(&bytes[data_at..data_end], SECTOR_BYTES).0)
}

fn dynamic_sector0(file: &mut File, footer: &VhdFooter) -> Result<Option<PayloadHint>, Error> {
    if footer.data_offset == u64::MAX {
        return Ok(None);
    }
    let file_len = file.metadata()?.len();
    let header_at = footer.data_offset;
    if header_at.saturating_add(DYNAMIC_HEADER_LEN as u64) > file_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(header_at))?;
    let mut header_bytes = [0u8; DYNAMIC_HEADER_LEN];
    file.read_exact(&mut header_bytes)?;
    let header = match DynamicHeader::parse(&header_bytes) {
        Ok(header) => header,
        Err(_) => return Ok(None),
    };
    if header.max_table_entries == 0 || header.table_offset + 4 > file_len {
        return Ok(Some(PayloadHint::Blank));
    }
    file.seek(SeekFrom::Start(header.table_offset))?;
    let mut entry = [0u8; 4];
    file.read_exact(&mut entry)?;
    let bat = u32::from_be_bytes(entry);
    if bat == 0xFFFF_FFFF {
        return Ok(Some(PayloadHint::Blank));
    }
    let bitmap = crate::core::vhd::bitmap_bytes_for_block(header.block_size) as u64;
    let data_at = u64::from(bat) * SECTOR_BYTES + bitmap;
    if data_at + SECTOR_BYTES > file_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(data_at))?;
    let mut sector = [0u8; 512];
    file.read_exact(&mut sector)?;
    Ok(Some(classify_payload_bytes(&sector, SECTOR_BYTES).0))
}

fn read_prefix(file: &mut File, file_size: u64, max: usize) -> Result<Vec<u8>, Error> {
    let len = usize::try_from(file_size).unwrap_or(max).min(max);
    let mut buf = vec![0u8; len];
    if len > 0 {
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut buf)?;
    }
    Ok(buf)
}

fn read_suffix(file: &mut File, file_size: u64, max: usize) -> Result<Vec<u8>, Error> {
    let len = usize::try_from(file_size).unwrap_or(max).min(max);
    let mut buf = vec![0u8; len];
    if len == 0 {
        return Ok(buf);
    }
    let start = file_size - len as u64;
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::vhd::VhdFooter;

    fn fixed_file(virtual_size: usize, payload: u8) -> Vec<u8> {
        let mut file = vec![payload; virtual_size];
        let footer = VhdFooter::fixed(virtual_size as u64, 10, [7; 16]).to_bytes();
        file.extend_from_slice(&footer);
        file
    }

    #[test]
    fn detects_fixed_dynamic_markers_and_foreign_containers() {
        let fixed = fixed_file(1024 * 1024, 0);
        let inspection = inspect_bytes(&fixed, "vhd");
        assert!(inspection.format.is_fixed_vhd_ok());
        assert_eq!(inspection.role, IoddRole::FixedHardDisk);
        assert_eq!(inspection.payload, PayloadHint::Blank);
        assert_eq!(inspection.virtual_size, 1024 * 1024);

        let rmd = inspect_bytes(&fixed, "rmd");
        assert_eq!(rmd.role, IoddRole::RemovableFlash);

        let mut corrupt = fixed.clone();
        let checksum_at = corrupt.len() - 512 + 64;
        corrupt[checksum_at] ^= 0xff;
        let bad = inspect_bytes(&corrupt, "vhd");
        assert!(matches!(
            bad.format,
            DetectedFormat::FixedVhd {
                checksum_ok: false,
                ..
            }
        ));

        assert!(matches!(
            inspect_bytes(b"vhdxfile\0\0\0\0", "vhdx").format,
            DetectedFormat::Vhdx {
                readable: false,
                ..
            }
        ));
        assert!(matches!(
            inspect_bytes(b"KDMV rest of header", "vmdk").format,
            DetectedFormat::SparseVmdk {
                readable: false,
                ..
            }
        ));
        assert!(matches!(
            inspect_bytes(b"# Disk DescriptorFile\nversion=1\n", "vmdk").format,
            DetectedFormat::VmdkDescriptor { readable: false }
        ));
        assert!(matches!(
            inspect_bytes(&vec![1u8; 1000], "img").format,
            DetectedFormat::Unaligned
        ));
    }

    #[test]
    fn detects_floppies_filesystems_and_partition_tables() {
        let blank = vec![0u8; 1_474_560];
        let floppy = inspect_bytes(&blank, "img");
        assert!(matches!(floppy.format, DetectedFormat::RawFloppy(_)));
        assert_eq!(inspect_bytes(&blank, "ima").role, IoddRole::Floppy);

        for (size, _) in FLOPPY_SIZES {
            let mut image = vec![0u8; *size as usize];
            image[0] = 0xEB;
            image[1] = 0x3C;
            image[2] = 0x90;
            image[11] = 0x00;
            image[12] = 0x02;
            assert!(matches!(
                inspect_bytes(&image, "vfd").format,
                DetectedFormat::RawFloppy(_)
            ));
        }

        let mut ntfs = vec![0u8; 1024];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(inspect_bytes(&ntfs, "img").payload, PayloadHint::Ntfs);

        let mut exfat = vec![0u8; 1024];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        assert_eq!(inspect_bytes(&exfat, "img").payload, PayloadHint::Exfat);

        let mut fat32 = vec![0u8; 1024];
        fat32[82..90].copy_from_slice(b"FAT32   ");
        assert_eq!(inspect_bytes(&fat32, "img").payload, PayloadHint::Fat32);

        let mut mbr = vec![0u8; 1024];
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr[450] = 0x07;
        assert_eq!(
            inspect_bytes(&mbr, "img").payload,
            PayloadHint::Mbr { partitions: 1 }
        );

        let mut gpt = vec![0u8; 1024];
        gpt[510] = 0x55;
        gpt[511] = 0xAA;
        gpt[450] = 0xEE;
        gpt[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(inspect_bytes(&gpt, "dsk").payload, PayloadHint::Gpt);
    }

    #[test]
    fn legacy_footer_and_renamed_vhd() {
        let full = VhdFooter::fixed(2048, 1, [1; 16]).to_bytes();
        let mut file = vec![0u8; 2048];
        file.extend_from_slice(&full[..511]);
        let inspection = inspect_bytes(&file, "vmdk");
        assert!(matches!(
            inspection.format,
            DetectedFormat::FixedVhd {
                legacy_footer: true,
                checksum_ok: true,
            }
        ));
        assert_eq!(inspection.role, IoddRole::NotLabeled);
    }
}
