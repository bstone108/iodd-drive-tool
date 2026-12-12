//! VHDX reader for fixed and dynamic images.
//!
//! The current header, region table, and metadata region yield the block size
//! and virtual size. Payload BAT entries are then copied or treated as zeros.
//! Images with a parent, an unreplayed log, or a partially present block are
//! refused. The file is never wrapped as a raw disk.

use crate::core::error::Error;
use crate::core::virtual_disk::{read_exact_at, VirtualDisk};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

const FILE_ID: [u8; 8] = *b"vhdxfile";
const HEADER_1: u64 = 64 * 1024;
const HEADER_2: u64 = 128 * 1024;
const REGION_1: u64 = 192 * 1024;
const REGION_2: u64 = 256 * 1024;
const HEADER_LEN: usize = 4096;
const REGION_LEN: usize = 64 * 1024;

const STATE_NOT_PRESENT: u64 = 0;
const STATE_UNDEFINED: u64 = 1;
const STATE_ZERO: u64 = 2;
const STATE_UNMAPPED: u64 = 3;
const STATE_FULLY_PRESENT: u64 = 6;
const STATE_PARTIALLY_PRESENT: u64 = 7;

#[derive(Clone, Debug)]
pub(crate) struct VhdxProbe {
    pub fixed: bool,
    pub virtual_size: u64,
    pub readable: bool,
    pub prefix: Vec<u8>,
    pub error: Option<String>,
}

pub(crate) struct VhdxDisk<R> {
    reader: R,
    virtual_size: u64,
    block_size: u64,
    fixed: bool,
    bat: Vec<u64>,
    file_len: u64,
    cached: Option<u64>,
    block: Vec<u8>,
}

pub(crate) fn identify<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<VhdxProbe>, Error> {
    if file_len < 8 {
        return Ok(None);
    }
    let mut magic = [0u8; 8];
    read_exact_at(reader, 0, &mut magic)?;
    if magic != FILE_ID {
        return Ok(None);
    }
    match VhdxDisk::parse(reader, file_len) {
        Ok(mut disk) => {
            let fixed = disk.fixed;
            let virtual_size = disk.virtual_size;
            let n = virtual_size.min(8192) as usize;
            let mut prefix = vec![0u8; n];
            if let Err(err) = disk.read_at(0, &mut prefix) {
                return Ok(Some(fail(fixed, virtual_size, err.to_string())));
            }
            Ok(Some(VhdxProbe {
                fixed,
                virtual_size,
                readable: true,
                prefix,
                error: None,
            }))
        }
        Err(err) => Ok(Some(fail(false, 0, err.to_string()))),
    }
}

pub(crate) fn open(path: &Path) -> Result<VhdxDisk<File>, Error> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut magic = [0u8; 8];
    if file_len >= 8 {
        read_exact_at(&mut file, 0, &mut magic)?;
    }
    if magic != FILE_ID {
        return Err(Error::invalid("This file is not a VHDX image."));
    }
    VhdxDisk::parse(file, file_len)
}

fn fail(fixed: bool, virtual_size: u64, message: impl Into<String>) -> VhdxProbe {
    VhdxProbe {
        fixed,
        virtual_size,
        readable: false,
        prefix: Vec::new(),
        error: Some(message.into()),
    }
}

struct Layout {
    virtual_size: u64,
    block_size: u64,
    fixed: bool,
    bat_offset: u64,
    bat_length: u64,
}

impl<R: Read + Seek> VhdxDisk<R> {
    fn parse(mut reader: R, file_len: u64) -> Result<Self, Error> {
        if file_len < REGION_2 + REGION_LEN as u64 {
            return Err(Error::invalid(
                "This VHDX header is truncated and cannot be converted.",
            ));
        }
        let header = read_active_header(&mut reader)?;
        if header.log_guid.iter().any(|byte| *byte != 0) {
            return Err(Error::unsupported(
                "This VHDX image has an unreplayed log and is not supported yet.",
            ));
        }
        let regions = read_regions(&mut reader)?;
        let layout = read_metadata(&mut reader, &regions, file_len)?;
        let blocks = layout.virtual_size.div_ceil(layout.block_size);
        if blocks == 0 || blocks > 4_000_000 {
            return Err(Error::invalid(
                "This VHDX block allocation table does not match the disk size.",
            ));
        }
        let bat_bytes = blocks.saturating_mul(8);
        if layout.bat_offset.saturating_add(bat_bytes) > file_len || bat_bytes > layout.bat_length {
            return Err(Error::invalid(
                "This VHDX block allocation table is truncated and cannot be converted.",
            ));
        }
        let mut raw = vec![0u8; bat_bytes as usize];
        read_exact_at(&mut reader, layout.bat_offset, &mut raw)?;
        let (chunks, _) = raw.as_chunks::<8>();
        let bat = chunks
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        Ok(Self {
            reader,
            virtual_size: layout.virtual_size,
            block_size: layout.block_size,
            fixed: layout.fixed,
            bat,
            file_len,
            cached: None,
            block: vec![0u8; layout.block_size as usize],
        })
    }
}

struct ActiveHeader {
    log_guid: [u8; 16],
}

fn read_active_header<R: Read + Seek>(reader: &mut R) -> Result<ActiveHeader, Error> {
    let first = read_header_at(reader, HEADER_1)?;
    let second = read_header_at(reader, HEADER_2)?;
    let chosen = match (first, second) {
        (Some(a), Some(b)) => {
            if a.sequence >= b.sequence {
                a
            } else {
                b
            }
        }
        (Some(header), None) | (None, Some(header)) => header,
        (None, None) => {
            return Err(Error::invalid(
                "This VHDX header is truncated and cannot be converted.",
            ));
        }
    };
    Ok(ActiveHeader {
        log_guid: chosen.log_guid,
    })
}

struct HeaderCandidate {
    sequence: u64,
    log_guid: [u8; 16],
}

fn read_header_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
) -> Result<Option<HeaderCandidate>, Error> {
    let mut buf = [0u8; HEADER_LEN];
    read_exact_at(reader, offset, &mut buf)?;
    if &buf[0..4] != b"head" {
        return Ok(None);
    }
    let stored = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    buf[4..8].fill(0);
    if crc32c(&buf) != stored {
        return Ok(None);
    }
    let version = u16::from_le_bytes(buf[66..68].try_into().unwrap());
    if version != 1 {
        return Err(Error::unsupported(format!(
            "VHDX header version {version} is not supported yet."
        )));
    }
    let mut log_guid = [0u8; 16];
    log_guid.copy_from_slice(&buf[48..64]);
    Ok(Some(HeaderCandidate {
        sequence: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        log_guid,
    }))
}

struct Regions {
    bat_offset: u64,
    bat_length: u32,
    metadata_offset: u64,
    metadata_length: u32,
}

fn read_regions<R: Read + Seek>(reader: &mut R) -> Result<Regions, Error> {
    let first = read_region_table(reader, REGION_1)?;
    if let Some(regions) = first {
        return Ok(regions);
    }
    read_region_table(reader, REGION_2)?.ok_or_else(|| {
        Error::invalid("This VHDX region table is truncated and cannot be converted.")
    })
}

fn read_region_table<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
) -> Result<Option<Regions>, Error> {
    let mut buf = vec![0u8; REGION_LEN];
    read_exact_at(reader, offset, &mut buf)?;
    if &buf[0..4] != b"regi" {
        return Ok(None);
    }
    let stored = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    buf[4..8].fill(0);
    if crc32c(&buf) != stored {
        return Ok(None);
    }
    let count = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    if count > 2047 {
        return Err(Error::invalid(
            "This VHDX region table is truncated and cannot be converted.",
        ));
    }
    let mut bat_offset = None;
    let mut bat_length = 0u32;
    let mut metadata_offset = None;
    let mut metadata_length = 0u32;
    for index in 0..count {
        let at = 16 + index as usize * 32;
        let guid = &buf[at..at + 16];
        let file_offset = u64::from_le_bytes(buf[at + 16..at + 24].try_into().unwrap());
        let length = u32::from_le_bytes(buf[at + 24..at + 28].try_into().unwrap());
        let required = u32::from_le_bytes(buf[at + 28..at + 32].try_into().unwrap());
        if guid
            == guid_bytes(
                0x2dc27766,
                0xf623,
                0x4200,
                [0x9d, 0x64, 0x11, 0x5e, 0x9b, 0xfd, 0x4a, 0x08],
            )
        {
            bat_offset = Some(file_offset);
            bat_length = length;
        } else if guid
            == guid_bytes(
                0x8b7ca206,
                0x4790,
                0x4b9a,
                [0xb8, 0xfe, 0x57, 0x5f, 0x05, 0x0f, 0x88, 0x6e],
            )
        {
            metadata_offset = Some(file_offset);
            metadata_length = length;
        } else if required != 0 {
            return Err(Error::unsupported(
                "This VHDX image has an unsupported required region and is not supported yet.",
            ));
        }
    }
    match (bat_offset, metadata_offset) {
        (Some(bat_offset), Some(metadata_offset)) => Ok(Some(Regions {
            bat_offset,
            bat_length,
            metadata_offset,
            metadata_length,
        })),
        _ => Err(Error::invalid(
            "This VHDX image is missing its block table or metadata region.",
        )),
    }
}

fn read_metadata<R: Read + Seek>(
    reader: &mut R,
    regions: &Regions,
    file_len: u64,
) -> Result<Layout, Error> {
    if regions
        .metadata_offset
        .saturating_add(u64::from(regions.metadata_length))
        > file_len
    {
        return Err(Error::invalid(
            "This VHDX metadata region is truncated and cannot be converted.",
        ));
    }
    let mut table = vec![0u8; regions.metadata_length as usize];
    read_exact_at(reader, regions.metadata_offset, &mut table)?;
    if table.len() < 32 || &table[0..8] != b"metadata" {
        return Err(Error::invalid(
            "This VHDX metadata region is truncated and cannot be converted.",
        ));
    }
    let count = u16::from_le_bytes(table[10..12].try_into().unwrap()) as usize;
    if 32 + count * 32 > table.len() {
        return Err(Error::invalid(
            "This VHDX metadata table is truncated and cannot be converted.",
        ));
    }
    let mut file_params = None;
    let mut virtual_size = None;
    for index in 0..count {
        let at = 32 + index * 32;
        let guid = &table[at..at + 16];
        let item_off = u32::from_le_bytes(table[at + 16..at + 20].try_into().unwrap()) as usize;
        let item_len = u32::from_le_bytes(table[at + 20..at + 24].try_into().unwrap()) as usize;
        if item_off.saturating_add(item_len) > table.len() {
            return Err(Error::invalid(
                "This VHDX metadata item is truncated and cannot be converted.",
            ));
        }
        let item = &table[item_off..item_off + item_len];
        if guid
            == guid_bytes(
                0xcaa16737,
                0xfa36,
                0x4d43,
                [0xb3, 0xb6, 0x33, 0xf0, 0xaa, 0x44, 0xe7, 0x6b],
            )
        {
            file_params = Some(item.to_vec());
        } else if guid
            == guid_bytes(
                0x2fa54224,
                0xcd1b,
                0x4876,
                [0xb2, 0x11, 0x5d, 0xbe, 0xd8, 0x3b, 0xf4, 0xb8],
            )
        {
            virtual_size = Some(item.to_vec());
        } else if guid
            == guid_bytes(
                0xa8d35f2d,
                0xb30b,
                0x454d,
                [0xab, 0xf7, 0xd3, 0xd8, 0x48, 0x34, 0xab, 0x0c],
            )
        {
            return Err(Error::unsupported(
                "This VHDX image has a parent disk, which this tool does not read.",
            ));
        }
    }
    let params = file_params.ok_or_else(|| {
        Error::invalid("This VHDX image is missing its file parameters and cannot be converted.")
    })?;
    let size_bytes = virtual_size.ok_or_else(|| {
        Error::invalid("This VHDX image is missing its virtual size and cannot be converted.")
    })?;
    if params.len() < 8 || size_bytes.len() < 8 {
        return Err(Error::invalid(
            "This VHDX metadata is truncated and cannot be converted.",
        ));
    }
    let block_size = u32::from_le_bytes(params[0..4].try_into().unwrap());
    let flags = u32::from_le_bytes(params[4..8].try_into().unwrap());
    if flags & 2 != 0 {
        return Err(Error::unsupported(
            "This VHDX image has a parent disk, which this tool does not read.",
        ));
    }
    if block_size < 1024 * 1024 || !block_size.is_power_of_two() || block_size > 256 * 1024 * 1024 {
        return Err(Error::unsupported(
            "This VHDX block size is not supported yet.",
        ));
    }
    let virtual_size = u64::from_le_bytes(size_bytes[0..8].try_into().unwrap());
    if virtual_size == 0 || !virtual_size.is_multiple_of(512) {
        return Err(Error::invalid(
            "This VHDX virtual disk size is not a positive multiple of 512 bytes.",
        ));
    }
    Ok(Layout {
        virtual_size,
        block_size: u64::from(block_size),
        fixed: flags & 1 != 0,
        bat_offset: regions.bat_offset,
        bat_length: u64::from(regions.bat_length),
    })
}

impl<R: Read + Seek> VirtualDisk for VhdxDisk<R> {
    fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if offset.saturating_add(buf.len() as u64) > self.virtual_size {
            return Err(Error::invalid(
                "A read went past the end of the VHDX virtual disk.",
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = pos / self.block_size;
            let within = (pos % self.block_size) as usize;
            let take = (self.block_size as usize - within).min(buf.len() - done);
            self.load_block(index)?;
            buf[done..done + take].copy_from_slice(&self.block[within..within + take]);
            done += take;
        }
        Ok(())
    }
}

impl<R: Read + Seek> VhdxDisk<R> {
    fn load_block(&mut self, index: u64) -> Result<(), Error> {
        if self.cached == Some(index) {
            return Ok(());
        }
        let entry = self.bat.get(index as usize).copied().ok_or_else(|| {
            Error::invalid("This VHDX block allocation table does not cover the virtual disk.")
        })?;
        let state = entry & 7;
        let file_offset = entry & !0xF_FFFFu64;
        match state {
            STATE_NOT_PRESENT | STATE_UNDEFINED | STATE_ZERO | STATE_UNMAPPED => {
                self.block.fill(0);
            }
            STATE_FULLY_PRESENT => {
                if file_offset.saturating_add(self.block_size) > self.file_len {
                    return Err(Error::invalid(
                        "This VHDX block is truncated and cannot be converted.",
                    ));
                }
                read_exact_at(&mut self.reader, file_offset, &mut self.block)?;
            }
            STATE_PARTIALLY_PRESENT => {
                return Err(Error::unsupported(
                    "Partially allocated VHDX blocks are not supported yet.",
                ));
            }
            _ => {
                return Err(Error::unsupported(
                    "This VHDX block state is not supported yet.",
                ));
            }
        }
        self.cached = Some(index);
        Ok(())
    }
}

fn guid_bytes(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let mut guid = [0u8; 16];
    guid[0..4].copy_from_slice(&data1.to_le_bytes());
    guid[4..6].copy_from_slice(&data2.to_le_bytes());
    guid[6..8].copy_from_slice(&data3.to_le_bytes());
    guid[8..16].copy_from_slice(&data4);
    guid
}

fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        let index = ((crc ^ u32::from(*byte)) & 0xff) as usize;
        crc = CRC32C_TABLE[index] ^ (crc >> 8);
    }
    !crc
}

const CRC32C_TABLE: [u32; 256] = crc32c_table();

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82f6_3b78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_the_castagnoli_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }
}
