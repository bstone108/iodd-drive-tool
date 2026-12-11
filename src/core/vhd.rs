//! Microsoft fixed, dynamic, and differencing VHD structures.
//!
//! Multi-byte fields are big-endian, matching the Virtual Hard Disk Image
//! Format Specification. The footer checksum is the one's complement of the
//! sum of the footer bytes with the checksum field set to zero.

use crate::core::error::Error;
use crate::core::limits::SECTOR_BYTES;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VHD_COOKIE: &[u8; 8] = b"conectix";
pub const DYNAMIC_COOKIE: &[u8; 8] = b"cxsparse";
pub const VHD_FOOTER_LEN: usize = 512;
pub const DYNAMIC_HEADER_LEN: usize = 1024;
pub const VHD_FEATURES: u32 = 0x0000_0002;
pub const VHD_VERSION: u32 = 0x0001_0000;
pub const CREATOR_APP: [u8; 4] = *b"win ";
pub const CREATOR_VERSION: u32 = 0x000A_0000;
pub const CREATOR_HOST_WINDOWS: u32 = 0x5769_326B;
/// Seconds from the Unix epoch to 2000-01-01 00:00:00 UTC.
pub const VHD_EPOCH_UNIX: u64 = 946_684_800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub cylinders: u16,
    pub heads: u8,
    pub sectors_per_track: u8,
}

impl Geometry {
    pub fn pack(self) -> u32 {
        (u32::from(self.cylinders) << 16)
            | (u32::from(self.heads) << 8)
            | u32::from(self.sectors_per_track)
    }

    pub fn unpack(raw: u32) -> Self {
        Self {
            cylinders: (raw >> 16) as u16,
            heads: ((raw >> 8) & 0xff) as u8,
            sectors_per_track: (raw & 0xff) as u8,
        }
    }
}

/// CHS geometry from the VHD specification.
///
/// Disks larger than the CHS address space keep their real size in the footer
/// and store the clamped geometry `65535/16/255`.
pub fn chs_geometry(virtual_size: u64) -> Geometry {
    let mut total_sectors = virtual_size / SECTOR_BYTES;
    let max_sectors = 65_535u64 * 16 * 255;
    if total_sectors > max_sectors {
        total_sectors = max_sectors;
    }

    let sectors_per_track: u64;
    let heads: u64;
    let cylinder_times_heads: u64;
    if total_sectors >= 65_535 * 16 * 63 {
        sectors_per_track = 255;
        heads = 16;
        cylinder_times_heads = total_sectors / sectors_per_track;
    } else {
        let mut sectors = 17u64;
        let mut cylinder_heads = total_sectors / sectors;
        let mut head_count = cylinder_heads.div_ceil(1024);
        if head_count < 4 {
            head_count = 4;
        }
        if cylinder_heads >= head_count * 1024 || head_count > 16 {
            sectors = 31;
            head_count = 16;
            cylinder_heads = total_sectors / sectors;
        }
        if cylinder_heads >= head_count * 1024 {
            sectors = 63;
            head_count = 16;
            cylinder_heads = total_sectors / sectors;
        }
        sectors_per_track = sectors;
        heads = head_count;
        cylinder_times_heads = cylinder_heads;
    }

    Geometry {
        cylinders: u16::try_from(cylinder_times_heads / heads).unwrap_or(u16::MAX),
        heads: u8::try_from(heads).unwrap_or(u8::MAX),
        sectors_per_track: u8::try_from(sectors_per_track).unwrap_or(u8::MAX),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskType {
    None,
    Reserved,
    Fixed,
    Dynamic,
    Differencing,
    Other(u32),
}

impl DiskType {
    pub fn from_u32(value: u32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::Reserved,
            2 => Self::Fixed,
            3 => Self::Dynamic,
            4 => Self::Differencing,
            other => Self::Other(other),
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Reserved => 1,
            Self::Fixed => 2,
            Self::Dynamic => 3,
            Self::Differencing => 4,
            Self::Other(value) => value,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Reserved => "Reserved",
            Self::Fixed => "Fixed",
            Self::Dynamic => "Dynamic",
            Self::Differencing => "Differencing",
            Self::Other(_) => "Unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VhdFooter {
    pub features: u32,
    pub format_version: u32,
    pub data_offset: u64,
    pub timestamp: u32,
    pub creator_app: [u8; 4],
    pub creator_version: u32,
    pub creator_os: u32,
    pub original_size: u64,
    pub current_size: u64,
    pub geometry: Geometry,
    pub disk_type: DiskType,
    pub uuid: [u8; 16],
    pub saved_state: u8,
    pub checksum_ok: bool,
    pub legacy_511: bool,
}

impl VhdFooter {
    pub fn fixed(virtual_size: u64, timestamp: u32, uuid: [u8; 16]) -> Self {
        Self {
            features: VHD_FEATURES,
            format_version: VHD_VERSION,
            data_offset: u64::MAX,
            timestamp,
            creator_app: CREATOR_APP,
            creator_version: CREATOR_VERSION,
            creator_os: CREATOR_HOST_WINDOWS,
            original_size: virtual_size,
            current_size: virtual_size,
            geometry: chs_geometry(virtual_size),
            disk_type: DiskType::Fixed,
            uuid,
            saved_state: 0,
            checksum_ok: true,
            legacy_511: false,
        }
    }

    pub fn fixed_now(virtual_size: u64) -> Self {
        Self::fixed(virtual_size, vhd_timestamp_now(), random_uuid())
    }

    pub fn to_bytes(&self) -> [u8; VHD_FOOTER_LEN] {
        let mut bytes = [0u8; VHD_FOOTER_LEN];
        bytes[0..8].copy_from_slice(VHD_COOKIE);
        bytes[8..12].copy_from_slice(&self.features.to_be_bytes());
        bytes[12..16].copy_from_slice(&self.format_version.to_be_bytes());
        bytes[16..24].copy_from_slice(&self.data_offset.to_be_bytes());
        bytes[24..28].copy_from_slice(&self.timestamp.to_be_bytes());
        bytes[28..32].copy_from_slice(&self.creator_app);
        bytes[32..36].copy_from_slice(&self.creator_version.to_be_bytes());
        bytes[36..40].copy_from_slice(&self.creator_os.to_be_bytes());
        bytes[40..48].copy_from_slice(&self.original_size.to_be_bytes());
        bytes[48..56].copy_from_slice(&self.current_size.to_be_bytes());
        bytes[56..60].copy_from_slice(&self.geometry.pack().to_be_bytes());
        bytes[60..64].copy_from_slice(&self.disk_type.as_u32().to_be_bytes());
        bytes[68..84].copy_from_slice(&self.uuid);
        bytes[84] = self.saved_state;
        let checksum = ones_complement_checksum(&bytes);
        bytes[64..68].copy_from_slice(&checksum.to_be_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8; VHD_FOOTER_LEN]) -> Result<Self, Error> {
        if &bytes[0..8] != VHD_COOKIE {
            return Err(Error::invalid("VHD footer is missing the conectix cookie."));
        }
        let mut zeroed = *bytes;
        zeroed[64..68].fill(0);
        let expected = ones_complement_checksum(&zeroed);
        let stored = u32::from_be_bytes(bytes[64..68].try_into().expect("4 bytes"));
        Ok(Self {
            features: u32::from_be_bytes(bytes[8..12].try_into().expect("4 bytes")),
            format_version: u32::from_be_bytes(bytes[12..16].try_into().expect("4 bytes")),
            data_offset: u64::from_be_bytes(bytes[16..24].try_into().expect("8 bytes")),
            timestamp: u32::from_be_bytes(bytes[24..28].try_into().expect("4 bytes")),
            creator_app: bytes[28..32].try_into().expect("4 bytes"),
            creator_version: u32::from_be_bytes(bytes[32..36].try_into().expect("4 bytes")),
            creator_os: u32::from_be_bytes(bytes[36..40].try_into().expect("4 bytes")),
            original_size: u64::from_be_bytes(bytes[40..48].try_into().expect("8 bytes")),
            current_size: u64::from_be_bytes(bytes[48..56].try_into().expect("8 bytes")),
            geometry: Geometry::unpack(u32::from_be_bytes(
                bytes[56..60].try_into().expect("4 bytes"),
            )),
            disk_type: DiskType::from_u32(u32::from_be_bytes(
                bytes[60..64].try_into().expect("4 bytes"),
            )),
            uuid: bytes[68..84].try_into().expect("16 bytes"),
            saved_state: bytes[84],
            checksum_ok: stored == expected,
            legacy_511: false,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicHeader {
    pub data_offset: u64,
    pub table_offset: u64,
    pub header_version: u32,
    pub max_table_entries: u32,
    pub block_size: u32,
    pub checksum_ok: bool,
}

impl DynamicHeader {
    pub fn to_bytes(&self) -> [u8; DYNAMIC_HEADER_LEN] {
        let mut bytes = [0u8; DYNAMIC_HEADER_LEN];
        bytes[0..8].copy_from_slice(DYNAMIC_COOKIE);
        bytes[8..16].copy_from_slice(&self.data_offset.to_be_bytes());
        bytes[16..24].copy_from_slice(&self.table_offset.to_be_bytes());
        bytes[24..28].copy_from_slice(&self.header_version.to_be_bytes());
        bytes[28..32].copy_from_slice(&self.max_table_entries.to_be_bytes());
        bytes[32..36].copy_from_slice(&self.block_size.to_be_bytes());
        let checksum = ones_complement_checksum(&bytes);
        bytes[36..40].copy_from_slice(&checksum.to_be_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8; DYNAMIC_HEADER_LEN]) -> Result<Self, Error> {
        if &bytes[0..8] != DYNAMIC_COOKIE {
            return Err(Error::invalid(
                "Dynamic VHD header is missing the cxsparse cookie.",
            ));
        }
        let mut zeroed = *bytes;
        zeroed[36..40].fill(0);
        let expected = ones_complement_checksum(&zeroed);
        let stored = u32::from_be_bytes(bytes[36..40].try_into().expect("4 bytes"));
        Ok(Self {
            data_offset: u64::from_be_bytes(bytes[8..16].try_into().expect("8 bytes")),
            table_offset: u64::from_be_bytes(bytes[16..24].try_into().expect("8 bytes")),
            header_version: u32::from_be_bytes(bytes[24..28].try_into().expect("4 bytes")),
            max_table_entries: u32::from_be_bytes(bytes[28..32].try_into().expect("4 bytes")),
            block_size: u32::from_be_bytes(bytes[32..36].try_into().expect("4 bytes")),
            checksum_ok: stored == expected,
        })
    }
}

pub fn ones_complement_checksum(bytes: &[u8]) -> u32 {
    let sum = bytes
        .iter()
        .fold(0u32, |acc, byte| acc.wrapping_add(u32::from(*byte)));
    !sum
}

pub fn vhd_timestamp_now() -> u32 {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let delta = seconds.saturating_sub(VHD_EPOCH_UNIX);
    u32::try_from(delta).unwrap_or(u32::MAX)
}

pub fn random_uuid() -> [u8; 16] {
    *uuid::Uuid::new_v4().as_bytes()
}

/// Locate a VHD footer at the last 512 bytes, or a legacy 511-byte footer.
pub fn find_footer(file: &[u8]) -> Option<(VhdFooter, usize)> {
    if file.len() >= VHD_FOOTER_LEN {
        let start = file.len() - VHD_FOOTER_LEN;
        if &file[start..start + 8] == VHD_COOKIE {
            let bytes: [u8; VHD_FOOTER_LEN] = file[start..].try_into().ok()?;
            return VhdFooter::parse(&bytes)
                .ok()
                .map(|footer| (footer, VHD_FOOTER_LEN));
        }
    }
    if file.len() >= VHD_FOOTER_LEN - 1 {
        let start = file.len() - (VHD_FOOTER_LEN - 1);
        if &file[start..start + 8] == VHD_COOKIE {
            let mut padded = [0u8; VHD_FOOTER_LEN];
            padded[..VHD_FOOTER_LEN - 1].copy_from_slice(&file[start..]);
            if let Ok(mut footer) = VhdFooter::parse(&padded) {
                footer.legacy_511 = true;
                return Some((footer, VHD_FOOTER_LEN - 1));
            }
        }
    }
    None
}

/// A bit in a dynamic-disk block bitmap. Bit 7 of the first byte is sector 0.
pub fn bitmap_sector_present(bitmap: &[u8], sector: usize) -> bool {
    let Some(byte) = bitmap.get(sector / 8) else {
        return false;
    };
    let shift = 7 - (sector % 8);
    (byte >> shift) & 1 == 1
}

pub fn bitmap_bytes_for_block(block_size: u32) -> usize {
    let sectors = (u64::from(block_size) / SECTOR_BYTES) as usize;
    let raw = sectors.div_ceil(8);
    raw.div_ceil(SECTOR_BYTES as usize) * SECTOR_BYTES as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_uuid() -> [u8; 16] {
        let mut uuid = [0u8; 16];
        for (index, byte) in uuid.iter_mut().enumerate() {
            *byte = index as u8;
        }
        // 00 11 22 33 44 55 66 77 88 99 aa bb cc dd ee ff
        uuid.copy_from_slice(&[
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ]);
        uuid
    }

    #[test]
    fn chs_matches_the_spec_vectors() {
        // 1 MiB = 2048 sectors -> 30/4/17.
        assert_eq!(
            chs_geometry(1024 * 1024),
            Geometry {
                cylinders: 30,
                heads: 4,
                sectors_per_track: 17
            }
        );
        // Forces the 31-sector branch.
        assert_eq!(
            chs_geometry(300_000 * 512),
            Geometry {
                cylinders: 604,
                heads: 16,
                sectors_per_track: 31
            }
        );
        // Forces the 63-sector branch.
        assert_eq!(
            chs_geometry(600_000 * 512),
            Geometry {
                cylinders: 595,
                heads: 16,
                sectors_per_track: 63
            }
        );
        // At or above 65535*16*63 sectors, geometry uses 255 sectors/track.
        let boundary = 65_535u64 * 16 * 63 * 512;
        let geometry = chs_geometry(boundary);
        assert_eq!(geometry.heads, 16);
        assert_eq!(geometry.sectors_per_track, 255);
        // 65535*16*63/255 = 259056 cylinder-heads, /16 = 16191 cylinders.
        assert_eq!(geometry.cylinders, 16_191);

        // Oversized disks clamp to 65535/16/255.
        let huge = 200 * 1024 * 1024 * 1024;
        assert_eq!(
            chs_geometry(huge),
            Geometry {
                cylinders: 65_535,
                heads: 16,
                sectors_per_track: 255
            }
        );
    }

    #[test]
    fn footer_matches_an_independent_checksum_vector() {
        let footer = VhdFooter::fixed(1024 * 1024, 0x1234_5678, sample_uuid());
        let bytes = footer.to_bytes();
        assert_eq!(&bytes[0..8], b"conectix");
        assert_eq!(&bytes[8..12], &VHD_FEATURES.to_be_bytes());
        assert_eq!(&bytes[16..24], &u64::MAX.to_be_bytes());
        assert_eq!(&bytes[28..32], b"win ");
        assert_eq!(&bytes[32..36], &CREATOR_VERSION.to_be_bytes());
        assert_eq!(&bytes[36..40], &CREATOR_HOST_WINDOWS.to_be_bytes());
        assert_eq!(
            u64::from_be_bytes(bytes[40..48].try_into().unwrap()),
            1024 * 1024
        );
        assert_eq!(
            &bytes[56..60],
            &((30u32 << 16) | (4 << 8) | 17).to_be_bytes()
        );
        assert_eq!(&bytes[60..64], &2u32.to_be_bytes());
        // Computed outside this crate for the fields above.
        assert_eq!(&bytes[64..68], &0xffff_e871u32.to_be_bytes());

        let mut zeroed = bytes;
        zeroed[64..68].fill(0);
        assert_eq!(ones_complement_checksum(&zeroed), 0xffff_e871);

        let parsed = VhdFooter::parse(&bytes).unwrap();
        assert!(parsed.checksum_ok);
        assert_eq!(parsed.disk_type, DiskType::Fixed);
        assert_eq!(parsed.current_size, 1024 * 1024);
        assert_eq!(parsed.uuid, sample_uuid());
        assert!(!parsed.legacy_511);
    }

    #[test]
    fn corrupt_checksum_is_detected() {
        let mut bytes = VhdFooter::fixed(1024 * 1024, 1, sample_uuid()).to_bytes();
        bytes[64] ^= 0xff;
        let parsed = VhdFooter::parse(&bytes).unwrap();
        assert!(!parsed.checksum_ok);
    }

    #[test]
    fn legacy_511_byte_footer_is_found_and_padded() {
        let full = VhdFooter::fixed(4096, 0x1234_5678, sample_uuid()).to_bytes();
        let mut file = vec![0xABu8; 4096];
        file.extend_from_slice(&full[..511]);
        let (footer, len) = find_footer(&file).unwrap();
        assert_eq!(len, 511);
        assert!(footer.legacy_511);
        assert!(footer.checksum_ok);
        assert_eq!(footer.current_size, 4096);
    }

    #[test]
    fn dynamic_header_checksum_round_trips() {
        let header = DynamicHeader {
            data_offset: u64::MAX,
            table_offset: 1536,
            header_version: VHD_VERSION,
            max_table_entries: 2,
            block_size: 4096,
            checksum_ok: true,
        };
        let bytes = header.to_bytes();
        assert_eq!(&bytes[0..8], b"cxsparse");
        assert_eq!(&bytes[36..40], &0xffff_f485u32.to_be_bytes());
        let parsed = DynamicHeader::parse(&bytes).unwrap();
        assert!(parsed.checksum_ok);
        assert_eq!(parsed.table_offset, 1536);
        assert_eq!(parsed.block_size, 4096);
    }

    #[test]
    fn bitmap_bits_are_most_significant_first() {
        assert!(bitmap_sector_present(&[0x80], 0));
        assert!(!bitmap_sector_present(&[0x80], 1));
        assert!(bitmap_sector_present(&[0x01], 7));
        assert!(!bitmap_sector_present(&[0x01], 0));
        assert_eq!(bitmap_bytes_for_block(4096), 512);
    }
}
