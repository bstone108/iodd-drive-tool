//! VirtualBox VDI reader.
//!
//! Dynamic and fixed images are expanded through the block map. Unallocated
//! (`0xFFFFFFFF`) and zero (`0xFFFFFFFE`) blocks read as zeros. Differencing
//! images and images with a parent UUID are refused.

use crate::core::error::Error;
use crate::core::virtual_disk::{read_exact_at, VirtualDisk};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

const ORACLE: &[u8] = b"<<< Oracle VM VirtualBox Disk Image >>>";
const SUN: &[u8] = b"<<< Sun VirtualBox Disk Image >>>";
const SUN_XVM: &[u8] = b"<<< Sun xVM VirtualBox Disk Image >>>";
const INNOTEK: &[u8] = b"<<< innotek VirtualBox Disk Image >>>";
const SIGNATURE: u32 = 0xbeda107f;
const VERSION: u32 = 0x0001_0001;
const TYPE_DYNAMIC: u32 = 1;
const TYPE_FIXED: u32 = 2;
const TYPE_DIFF: u32 = 3;
const BLOCK_FREE: u32 = 0xffff_ffff;
const BLOCK_ZERO: u32 = 0xffff_fffe;

#[derive(Clone, Debug)]
pub(crate) struct VdiProbe {
    pub fixed: bool,
    pub virtual_size: u64,
    pub readable: bool,
    pub prefix: Vec<u8>,
    pub error: Option<String>,
}

pub(crate) struct VdiDisk<R> {
    reader: R,
    virtual_size: u64,
    block_size: u64,
    data_offset: u64,
    blocks: Vec<u32>,
    allocated: u32,
    fixed: bool,
    file_len: u64,
    cached: Option<u32>,
    block: Vec<u8>,
}

pub(crate) fn identify<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<VdiProbe>, Error> {
    if !looks_like_vdi(reader, file_len)? {
        return Ok(None);
    }
    match VdiDisk::parse(reader, file_len) {
        Ok(mut disk) => {
            let fixed = disk.fixed;
            let virtual_size = disk.virtual_size;
            let n = virtual_size.min(8192) as usize;
            let mut prefix = vec![0u8; n];
            if let Err(err) = disk.read_at(0, &mut prefix) {
                return Ok(Some(fail(fixed, virtual_size, err.to_string())));
            }
            Ok(Some(VdiProbe {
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

pub(crate) fn open(path: &Path) -> Result<VdiDisk<File>, Error> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if !looks_like_vdi(&mut file, file_len)? {
        return Err(Error::invalid("This file is not a VDI image."));
    }
    VdiDisk::parse(file, file_len)
}

fn fail(fixed: bool, virtual_size: u64, message: impl Into<String>) -> VdiProbe {
    VdiProbe {
        fixed,
        virtual_size,
        readable: false,
        prefix: Vec::new(),
        error: Some(message.into()),
    }
}

fn looks_like_vdi<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<bool, Error> {
    if file_len < 72 {
        return Ok(false);
    }
    let mut pre = [0u8; 72];
    read_exact_at(reader, 0, &mut pre)?;
    let banner = pre.starts_with(ORACLE)
        || pre.starts_with(SUN)
        || pre.starts_with(SUN_XVM)
        || pre.starts_with(INNOTEK);
    let signature = u32::from_le_bytes(pre[64..68].try_into().unwrap());
    Ok(banner || signature == SIGNATURE)
}

impl<R: Read + Seek> VdiDisk<R> {
    fn parse(mut reader: R, file_len: u64) -> Result<Self, Error> {
        if file_len < 72 + 384 {
            return Err(Error::invalid(
                "This VDI image is truncated and cannot be converted.",
            ));
        }
        let mut pre = [0u8; 72];
        read_exact_at(&mut reader, 0, &mut pre)?;
        let signature = u32::from_le_bytes(pre[64..68].try_into().unwrap());
        let version = u32::from_le_bytes(pre[68..72].try_into().unwrap());
        if signature != SIGNATURE {
            return Err(Error::invalid(
                "This VDI image does not have the VirtualBox signature and cannot be converted.",
            ));
        }
        if version != VERSION {
            return Err(Error::unsupported(format!(
                "VDI version {version:#x} is not supported yet."
            )));
        }
        let mut header = [0u8; 400];
        read_exact_at(&mut reader, 72, &mut header)?;
        let header_bytes = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if header_bytes < 384 {
            return Err(Error::invalid(
                "This VDI header is truncated and cannot be converted.",
            ));
        }
        let image_type = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let blocks_offset = u32::from_le_bytes(header[268..272].try_into().unwrap());
        let data_offset = u32::from_le_bytes(header[272..276].try_into().unwrap());
        let disk_size = u64::from_le_bytes(header[296..304].try_into().unwrap());
        let block_size = u32::from_le_bytes(header[304..308].try_into().unwrap());
        let blocks_in_image = u32::from_le_bytes(header[312..316].try_into().unwrap());
        let blocks_allocated = u32::from_le_bytes(header[316..320].try_into().unwrap());
        let parent = &header[368..384];
        if image_type == TYPE_DIFF || parent.iter().any(|byte| *byte != 0) {
            return Err(Error::unsupported(
                "This VDI is a differencing image and needs its parent, which this tool does not read.",
            ));
        }
        if image_type != TYPE_DYNAMIC && image_type != TYPE_FIXED {
            return Err(Error::unsupported(
                "This VDI image type is not supported yet.",
            ));
        }
        if block_size == 0 || disk_size == 0 || !disk_size.is_multiple_of(512) {
            return Err(Error::invalid(
                "This VDI virtual disk size is not a positive multiple of 512 bytes.",
            ));
        }
        if block_size > 128 * 1024 * 1024 {
            return Err(Error::unsupported(
                "This VDI block size is not supported yet.",
            ));
        }
        let need = disk_size.div_ceil(u64::from(block_size));
        if u64::from(blocks_in_image) != need || blocks_in_image > 4_000_000 {
            return Err(Error::invalid(
                "This VDI block map does not match the disk size.",
            ));
        }
        let map_bytes = u64::from(blocks_in_image).saturating_mul(4);
        if u64::from(blocks_offset).saturating_add(map_bytes) > file_len {
            return Err(Error::invalid(
                "This VDI block map is truncated and cannot be converted.",
            ));
        }
        let mut raw = vec![0u8; map_bytes as usize];
        read_exact_at(&mut reader, u64::from(blocks_offset), &mut raw)?;
        let (chunks, _) = raw.as_chunks::<4>();
        let blocks = chunks
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        Ok(Self {
            reader,
            virtual_size: disk_size,
            block_size: u64::from(block_size),
            data_offset: u64::from(data_offset),
            blocks,
            allocated: blocks_allocated,
            fixed: image_type == TYPE_FIXED,
            file_len,
            cached: None,
            block: vec![0u8; block_size as usize],
        })
    }
}

impl<R: Read + Seek> VirtualDisk for VdiDisk<R> {
    fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if offset.saturating_add(buf.len() as u64) > self.virtual_size {
            return Err(Error::invalid(
                "A read went past the end of the VDI virtual disk.",
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = (pos / self.block_size) as u32;
            let within = (pos % self.block_size) as usize;
            let take = (self.block_size as usize - within).min(buf.len() - done);
            self.load_block(index)?;
            buf[done..done + take].copy_from_slice(&self.block[within..within + take]);
            done += take;
        }
        Ok(())
    }
}

impl<R: Read + Seek> VdiDisk<R> {
    fn load_block(&mut self, index: u32) -> Result<(), Error> {
        if self.cached == Some(index) {
            return Ok(());
        }
        let Some(entry) = self.blocks.get(index as usize).copied() else {
            return Err(Error::invalid(
                "This VDI block map does not cover the virtual disk.",
            ));
        };
        if entry == BLOCK_FREE || entry == BLOCK_ZERO {
            self.block.fill(0);
            self.cached = Some(index);
            return Ok(());
        }
        if entry >= self.allocated {
            return Err(Error::invalid(
                "This VDI block map points outside the allocated data.",
            ));
        }
        let at = self
            .data_offset
            .saturating_add(u64::from(entry).saturating_mul(self.block_size));
        if at.saturating_add(self.block_size) > self.file_len {
            return Err(Error::invalid(
                "This VDI data block is truncated and cannot be converted.",
            ));
        }
        read_exact_at(&mut self.reader, at, &mut self.block)?;
        self.cached = Some(index);
        Ok(())
    }
}
