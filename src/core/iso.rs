//! ISO 9660 and UDF volume recognition.
//!
//! An ISO file is the disc sector stream, not a container with a separate
//! payload. Detection reports the volume label. Conversion copies those sectors
//! into a disk image; iODD already mounts `.iso` directly as an optical disc.

use crate::core::error::Error;
use crate::core::virtual_disk::read_exact_at;
use std::io::{Read, Seek};

const SECTOR: u64 = 2048;
const SYSTEM_AREA: u64 = 16 * SECTOR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpticalKind {
    Iso9660,
    Udf,
    Both,
}

#[derive(Clone, Debug)]
pub(crate) struct IsoProbe {
    pub kind: OpticalKind,
    pub label: String,
    pub hybrid: bool,
    pub file_size: u64,
    pub prefix: Vec<u8>,
    pub error: Option<String>,
}

pub(crate) fn identify<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<IsoProbe>, Error> {
    if file_len < SYSTEM_AREA + 6 {
        return Ok(None);
    }
    let mut descriptor = [0u8; 2048];
    read_exact_at(reader, SYSTEM_AREA, &mut descriptor)?;
    let id = &descriptor[1..6];
    let iso = id == b"CD001";
    let udf_boot = id == b"BEA01" || id == b"NSR02" || id == b"NSR03";
    if !iso && !udf_boot {
        return Ok(None);
    }
    let mut saw_iso = iso && descriptor[0] == 1;
    let mut saw_udf = udf_boot;
    let mut label = if saw_iso {
        volume_label(&descriptor)
    } else {
        String::new()
    };
    if iso && descriptor[0] != 1 {
        // The first descriptor might be a boot record. Keep scanning.
        saw_iso = false;
    }
    for index in 1..16 {
        let at = SYSTEM_AREA + index * SECTOR;
        if at + 6 > file_len {
            break;
        }
        read_exact_at(reader, at, &mut descriptor)?;
        let kind = &descriptor[1..6];
        if descriptor[0] == 255 && kind == b"CD001" {
            break;
        }
        if kind == b"CD001" && descriptor[0] == 1 {
            saw_iso = true;
            if label.is_empty() {
                label = volume_label(&descriptor);
            }
        } else if kind == b"NSR02" || kind == b"NSR03" || kind == b"BEA01" {
            saw_udf = true;
        } else if kind != b"CD001" && kind != b"TEA01" && kind != b"BOOT2" && descriptor[0] == 255 {
            break;
        }
    }
    let kind = match (saw_iso, saw_udf) {
        (true, true) => OpticalKind::Both,
        (false, true) => OpticalKind::Udf,
        _ => OpticalKind::Iso9660,
    };
    let mut boot = [0u8; 512];
    let prefix_len = usize::try_from(file_len.min(512)).unwrap_or(0);
    read_exact_at(reader, 0, &mut boot[..prefix_len])?;
    let hybrid = prefix_len >= 512 && boot[510] == 0x55 && boot[511] == 0xAA;
    let mut prefix = boot[..prefix_len].to_vec();
    if file_len > 512 {
        let extra = usize::try_from(file_len.min(8192) - 512).unwrap_or(0);
        if extra > 0 {
            let mut more = vec![0u8; extra];
            read_exact_at(reader, 512, &mut more)?;
            prefix.extend_from_slice(&more);
        }
    }
    let error = if !file_len.is_multiple_of(512) {
        Some(
            "This optical image is not a multiple of 512 bytes, so it cannot be converted to a disk image."
                .to_string(),
        )
    } else {
        None
    };
    Ok(Some(IsoProbe {
        kind,
        label: label.trim().trim_matches('\0').trim().to_string(),
        hybrid,
        file_size: file_len,
        prefix,
        error,
    }))
}

fn volume_label(descriptor: &[u8]) -> String {
    let raw = &descriptor[40..72];
    String::from_utf8_lossy(raw)
        .trim()
        .trim_matches('\0')
        .trim()
        .to_string()
}
