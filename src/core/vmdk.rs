//! Sparse and descriptor-backed VMDK reader.
//!
//! Monolithic sparse `KDMV` images are read through the grain directory and
//! grain tables. A grain table entry of 0 is unallocated (zeros). Entry 1 is a
//! zero grain when the zeroed-grain flag is set. Compressed grains use the
//! 12-byte marker plus a zlib stream. A text descriptor with one flat or sparse
//! extent is read from the sibling file. Split extents, differencing disks, and
//! legacy `COWD` images are refused instead of being copied as raw bytes.

use crate::core::error::Error;
use crate::core::virtual_disk::{read_exact_at, VirtualDisk};
use flate2::read::ZlibDecoder;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Component, Path, PathBuf};

const KDMV: [u8; 4] = *b"KDMV";
const COWD: [u8; 4] = *b"COWD";
const FLAG_ZERO_GRAIN: u32 = 1 << 2;
const FLAG_COMPRESS: u32 = 1 << 16;
const FLAG_MARKER: u32 = 1 << 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VmdkClass {
    Sparse { compressed: bool },
    Descriptor,
    Cowd,
}

#[derive(Clone, Debug)]
pub(crate) struct VmdkProbe {
    pub class: VmdkClass,
    pub virtual_size: u64,
    pub readable: bool,
    pub prefix: Vec<u8>,
    pub error: Option<String>,
}

pub(crate) struct VmdkDisk<R> {
    inner: Inner<R>,
    virtual_size: u64,
}

enum Inner<R> {
    Sparse(Sparse<R>),
    Flat { file: File, offset: u64 },
    Zero,
}

struct Sparse<R> {
    file: R,
    file_len: u64,
    grain_bytes: u64,
    num_gtes: u32,
    gd: Vec<u32>,
    compressed: bool,
    zero_grain: bool,
    gt_index: Option<u64>,
    gt: Vec<u32>,
    cached_grain: Option<u64>,
    grain: Vec<u8>,
}

pub(crate) fn identify<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    path: Option<&Path>,
) -> Result<Option<VmdkProbe>, Error> {
    if file_len < 4 {
        return Ok(None);
    }
    let mut magic = [0u8; 4];
    read_exact_at(reader, 0, &mut magic)?;
    if magic == COWD {
        return Ok(Some(unreadable(
            VmdkClass::Cowd,
            0,
            "Legacy COWD VMDK images are not supported yet.",
        )));
    }
    let descriptor = starts_with_descriptor(reader, file_len)?;
    if magic != KDMV && !descriptor {
        return Ok(None);
    }
    if magic == KDMV {
        return finish_probe(VmdkDisk::from_sparse(reader, file_len), false);
    }
    finish_probe(open_descriptor(reader, file_len, path), true)
}

fn finish_probe<R: Read + Seek>(
    loaded: Result<VmdkDisk<R>, Error>,
    descriptor: bool,
) -> Result<Option<VmdkProbe>, Error> {
    match loaded {
        Ok(mut disk) => {
            let class = match &disk.inner {
                Inner::Sparse(sparse) => VmdkClass::Sparse {
                    compressed: sparse.compressed,
                },
                Inner::Flat { .. } | Inner::Zero => VmdkClass::Descriptor,
            };
            let n = disk.virtual_size.min(8192) as usize;
            let mut prefix = vec![0u8; n];
            if let Err(err) = disk.read_at(0, &mut prefix) {
                return Ok(Some(unreadable(class, disk.virtual_size, err.to_string())));
            }
            Ok(Some(VmdkProbe {
                class,
                virtual_size: disk.virtual_size,
                readable: true,
                prefix,
                error: None,
            }))
        }
        Err(err) => {
            let class = if descriptor {
                VmdkClass::Descriptor
            } else {
                VmdkClass::Sparse { compressed: false }
            };
            Ok(Some(unreadable(class, 0, err.to_string())))
        }
    }
}

pub(crate) fn open(path: &Path) -> Result<VmdkDisk<File>, Error> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut magic = [0u8; 4];
    if file_len >= 4 {
        read_exact_at(&mut file, 0, &mut magic)?;
    }
    if magic == COWD {
        return Err(Error::unsupported(
            "Legacy COWD VMDK images are not supported yet.",
        ));
    }
    if magic == KDMV {
        return VmdkDisk::from_sparse(file, file_len);
    }
    if starts_with_descriptor(&mut file, file_len)? {
        return open_descriptor(file, file_len, Some(path));
    }
    Err(Error::invalid("This file is not a VMDK image."))
}

fn unreadable(class: VmdkClass, virtual_size: u64, message: impl Into<String>) -> VmdkProbe {
    VmdkProbe {
        class,
        virtual_size,
        readable: false,
        prefix: Vec::new(),
        error: Some(message.into()),
    }
}

fn starts_with_descriptor<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<bool, Error> {
    let n = usize::try_from(file_len.min(64)).unwrap_or(0);
    if n < 22 {
        return Ok(false);
    }
    let mut buf = vec![0u8; n];
    read_exact_at(reader, 0, &mut buf)?;
    Ok(buf.starts_with(b"# Disk DescriptorFile"))
}

impl<R: Read + Seek> VmdkDisk<R> {
    fn from_sparse(mut reader: R, file_len: u64) -> Result<Self, Error> {
        if file_len < 512 {
            return Err(Error::invalid(
                "This Sparse VMDK header is truncated and cannot be converted.",
            ));
        }
        let header = read_sparse_header(&mut reader)?;
        if let Some(text) = read_embedded_descriptor(&mut reader, &header, file_len)? {
            let _ = parse_descriptor(&text)?;
        }
        let virtual_size = header.virtual_size;
        let sparse = Sparse::new(reader, file_len, &header)?;
        Ok(Self {
            inner: Inner::Sparse(sparse),
            virtual_size,
        })
    }
}

fn open_descriptor<R: Read + Seek>(
    reader: R,
    file_len: u64,
    path: Option<&Path>,
) -> Result<VmdkDisk<File>, Error> {
    let mut reader = reader;
    let text = read_text(&mut reader, file_len.min(1024 * 1024))?;
    let plan = parse_descriptor(&text)?;
    let path = path.ok_or_else(|| {
        Error::unsupported(
            "This VMDK descriptor points at a separate extent. Open the descriptor from disk so that extent can be read.",
        )
    })?;
    match plan {
        Plan::Zero { sectors } => Ok(VmdkDisk {
            virtual_size: sectors.saturating_mul(512),
            inner: Inner::Zero,
        }),
        Plan::Flat {
            name,
            sectors,
            offset_sectors,
        } => {
            let extent = extent_path(path, &name)?;
            let file = File::open(&extent).map_err(|_| {
                Error::invalid(format!(
                    "The VMDK flat extent \"{name}\" was not found next to the descriptor."
                ))
            })?;
            let virtual_size = sectors.saturating_mul(512);
            let offset = offset_sectors.saturating_mul(512);
            if offset.saturating_add(virtual_size) > file.metadata()?.len() {
                return Err(Error::invalid(
                    "The VMDK flat extent is shorter than the descriptor says.",
                ));
            }
            Ok(VmdkDisk {
                virtual_size,
                inner: Inner::Flat { file, offset },
            })
        }
        Plan::Sparse { name } => {
            let extent = extent_path(path, &name)?;
            if path.file_name() == extent.file_name() {
                return Err(Error::invalid(
                    "This VMDK descriptor names itself as a sparse extent, but the file is not a KDMV image.",
                ));
            }
            let file = File::open(&extent).map_err(|_| {
                Error::invalid(format!(
                    "The VMDK sparse extent \"{name}\" was not found next to the descriptor."
                ))
            })?;
            let len = file.metadata()?.len();
            VmdkDisk::from_sparse(file, len)
        }
    }
}

struct SparseHeader {
    virtual_size: u64,
    grain_sectors: u64,
    descriptor_offset: u64,
    descriptor_sectors: u64,
    num_gtes: u32,
    gd_offset: u64,
    rgd_offset: u64,
    compressed: bool,
    zero_grain: bool,
}

fn read_sparse_header<R: Read + Seek>(reader: &mut R) -> Result<SparseHeader, Error> {
    let mut buf = [0u8; 512];
    read_exact_at(reader, 0, &mut buf)?;
    if buf[0..4] != KDMV {
        return Err(Error::invalid(
            "This Sparse VMDK header is truncated and cannot be converted.",
        ));
    }
    let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
    if !(1..=3).contains(&version) {
        return Err(Error::unsupported(format!(
            "Sparse VMDK version {version} is not supported yet."
        )));
    }
    let flags = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    let capacity = u64::from_le_bytes(buf[12..20].try_into().unwrap());
    let grain_sectors = u64::from_le_bytes(buf[20..28].try_into().unwrap());
    let descriptor_offset = u64::from_le_bytes(buf[28..36].try_into().unwrap());
    let descriptor_sectors = u64::from_le_bytes(buf[36..44].try_into().unwrap());
    let num_gtes = u32::from_le_bytes(buf[44..48].try_into().unwrap());
    let rgd_offset = u64::from_le_bytes(buf[48..56].try_into().unwrap());
    let gd_offset = u64::from_le_bytes(buf[56..64].try_into().unwrap());
    let compress_algorithm = u16::from_le_bytes(buf[77..79].try_into().unwrap());
    let Some(virtual_size) = capacity.checked_mul(512) else {
        return Err(Error::invalid(
            "This Sparse VMDK virtual disk size is not usable.",
        ));
    };
    if virtual_size == 0 || !virtual_size.is_multiple_of(512) {
        return Err(Error::invalid(
            "This Sparse VMDK virtual disk size is not usable.",
        ));
    }
    if grain_sectors == 0 || !grain_sectors.is_power_of_two() || grain_sectors > 262_144 {
        return Err(Error::unsupported(
            "This Sparse VMDK uses a grain size that is not supported yet.",
        ));
    }
    if num_gtes == 0 || num_gtes > 4096 {
        return Err(Error::unsupported(
            "This Sparse VMDK grain table size is not supported yet.",
        ));
    }
    let compressed = compress_algorithm == 1 || flags & FLAG_COMPRESS != 0;
    if compressed && flags & FLAG_MARKER == 0 {
        return Err(Error::unsupported(
            "This compressed VMDK has no grain markers and is not supported yet.",
        ));
    }
    Ok(SparseHeader {
        virtual_size,
        grain_sectors,
        descriptor_offset,
        descriptor_sectors,
        num_gtes,
        gd_offset,
        rgd_offset,
        compressed,
        zero_grain: flags & FLAG_ZERO_GRAIN != 0,
    })
}

fn read_embedded_descriptor<R: Read + Seek>(
    reader: &mut R,
    header: &SparseHeader,
    file_len: u64,
) -> Result<Option<String>, Error> {
    if header.descriptor_offset == 0 || header.descriptor_sectors == 0 {
        return Ok(None);
    }
    let at = header.descriptor_offset.saturating_mul(512);
    let len = header.descriptor_sectors.saturating_mul(512);
    if at.saturating_add(len) > file_len || len > 1024 * 1024 {
        return Err(Error::invalid(
            "This Sparse VMDK descriptor is truncated and cannot be converted.",
        ));
    }
    let mut buf = vec![0u8; len as usize];
    read_exact_at(reader, at, &mut buf)?;
    let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
    Ok(Some(String::from_utf8_lossy(&buf[..end]).into_owned()))
}

fn read_text<R: Read + Seek>(reader: &mut R, len: u64) -> Result<String, Error> {
    let n = usize::try_from(len).unwrap_or(0);
    let mut buf = vec![0u8; n];
    if n > 0 {
        read_exact_at(reader, 0, &mut buf)?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

enum Plan {
    Sparse {
        name: String,
    },
    Flat {
        name: String,
        sectors: u64,
        offset_sectors: u64,
    },
    Zero {
        sectors: u64,
    },
}

fn parse_descriptor(text: &str) -> Result<Plan, Error> {
    let mut parent_cid = None;
    let mut parent_hint = None;
    let mut extents = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(value) = line.strip_prefix("parentCID=") {
            parent_cid = Some(value.trim().trim_matches('"').to_ascii_lowercase());
        } else if let Some(value) = line.strip_prefix("parentFileNameHint=") {
            parent_hint = Some(value.trim().trim_matches('"').to_string());
        } else if let Some(extent) = parse_extent(line) {
            extents.push(extent);
        }
    }
    if parent_cid.as_deref().is_some_and(|cid| cid != "ffffffff")
        || parent_hint.as_deref().is_some_and(|hint| !hint.is_empty())
    {
        return Err(Error::unsupported(
            "This VMDK is a differencing disk and needs its parent image, which this tool does not read.",
        ));
    }
    if extents.len() > 1 {
        return Err(Error::unsupported(
            "This VMDK is split across multiple extents, which is not supported yet.",
        ));
    }
    let Some(extent) = extents.pop() else {
        return Err(Error::invalid(
            "This VMDK descriptor does not list a supported disk extent.",
        ));
    };
    if extent.access.eq_ignore_ascii_case("NOACCESS") {
        return Err(Error::unsupported(
            "This VMDK extent is marked NOACCESS and cannot be converted.",
        ));
    }
    match extent.kind.to_ascii_uppercase().as_str() {
        "SPARSE" => Ok(Plan::Sparse { name: extent.name }),
        "FLAT" => Ok(Plan::Flat {
            name: extent.name,
            sectors: extent.sectors,
            offset_sectors: extent.offset_sectors,
        }),
        "ZERO" => Ok(Plan::Zero {
            sectors: extent.sectors,
        }),
        other => Err(Error::unsupported(format!(
            "VMDK extent type {other} is not supported yet."
        ))),
    }
}

struct Extent {
    access: String,
    sectors: u64,
    kind: String,
    name: String,
    offset_sectors: u64,
}

fn parse_extent(line: &str) -> Option<Extent> {
    let tokens = split_tokens(line);
    if tokens.len() < 4 {
        return None;
    }
    let access = tokens[0].as_str();
    if !matches!(
        access.to_ascii_uppercase().as_str(),
        "RW" | "RDONLY" | "NOACCESS"
    ) {
        return None;
    }
    let sectors = tokens[1].parse::<u64>().ok()?;
    let kind = tokens[2].clone();
    let name = tokens[3].clone();
    let offset_sectors = tokens
        .get(4)
        .and_then(|token| token.parse().ok())
        .unwrap_or(0);
    Some(Extent {
        access: access.to_string(),
        sectors,
        kind,
        name,
        offset_sectors,
    })
}

fn split_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in line.chars() {
        match ch {
            '"' => quoted = !quoted,
            ch if ch.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn extent_path(descriptor: &Path, name: &str) -> Result<PathBuf, Error> {
    let name = name.replace('\\', "/");
    if name.contains('\0') {
        return Err(Error::unsupported(
            "This VMDK extent path is not supported yet.",
        ));
    }
    let rel = Path::new(&name);
    if rel.is_absolute()
        || rel
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(Error::unsupported(
            "This VMDK extent path is not supported yet.",
        ));
    }
    match descriptor.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent.join(rel)),
        _ => Ok(rel.to_path_buf()),
    }
}

impl<R: Read + Seek> Sparse<R> {
    fn new(mut file: R, file_len: u64, header: &SparseHeader) -> Result<Self, Error> {
        let grains = header
            .virtual_size
            .div_ceil(header.grain_sectors.saturating_mul(512));
        let tables = grains.div_ceil(u64::from(header.num_gtes));
        if tables == 0 || tables > 1_000_000 {
            return Err(Error::invalid(
                "This Sparse VMDK grain directory does not cover the virtual disk.",
            ));
        }
        let gd_sector = if header.gd_offset != 0 {
            header.gd_offset
        } else {
            header.rgd_offset
        };
        if gd_sector == 0 {
            return Err(Error::unsupported(
                "This Sparse VMDK has no grain directory and is not supported yet.",
            ));
        }
        let gd_at = gd_sector.saturating_mul(512);
        let gd_bytes = tables.saturating_mul(4);
        if gd_at.saturating_add(gd_bytes) > file_len {
            return Err(Error::invalid(
                "This Sparse VMDK grain directory is truncated and cannot be converted.",
            ));
        }
        let mut raw = vec![0u8; gd_bytes as usize];
        read_exact_at(&mut file, gd_at, &mut raw)?;
        let (chunks, _) = raw.as_chunks::<4>();
        let gd = chunks
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        let grain_bytes = header.grain_sectors.saturating_mul(512);
        Ok(Self {
            file,
            file_len,
            grain_bytes,
            num_gtes: header.num_gtes,
            gd,
            compressed: header.compressed,
            zero_grain: header.zero_grain,
            gt_index: None,
            gt: Vec::new(),
            cached_grain: None,
            grain: vec![0u8; grain_bytes as usize],
        })
    }

    fn load_grain(&mut self, index: u64) -> Result<(), Error> {
        if self.cached_grain == Some(index) {
            return Ok(());
        }
        let gtes = u64::from(self.num_gtes);
        let gt_index = index / gtes;
        let gte_index = (index % gtes) as usize;
        let Some(gt_sector) = self.gd.get(gt_index as usize).copied() else {
            self.grain.fill(0);
            self.cached_grain = Some(index);
            return Ok(());
        };
        if gt_sector == 0 {
            self.grain.fill(0);
            self.cached_grain = Some(index);
            return Ok(());
        }
        if self.gt_index != Some(gt_index) {
            self.read_gt(gt_index, gt_sector)?;
        }
        let gte = self.gt.get(gte_index).copied().ok_or_else(|| {
            Error::invalid("This Sparse VMDK grain table is truncated and cannot be converted.")
        })?;
        if gte == 0 || (self.zero_grain && gte == 1) {
            self.grain.fill(0);
            self.cached_grain = Some(index);
            return Ok(());
        }
        let at = u64::from(gte).saturating_mul(512);
        if self.compressed {
            self.grain =
                read_compressed_grain(&mut self.file, at, self.grain.len(), self.file_len)?;
        } else if at.saturating_add(self.grain_bytes) > self.file_len {
            return Err(Error::invalid(
                "This Sparse VMDK grain is truncated and cannot be converted.",
            ));
        } else {
            read_exact_at(&mut self.file, at, &mut self.grain)?;
        }
        self.cached_grain = Some(index);
        Ok(())
    }

    fn read_gt(&mut self, gt_index: u64, gt_sector: u32) -> Result<(), Error> {
        let at = u64::from(gt_sector).saturating_mul(512);
        let bytes = u64::from(self.num_gtes).saturating_mul(4);
        if at.saturating_add(bytes) > self.file_len {
            return Err(Error::invalid(
                "This Sparse VMDK grain table is truncated and cannot be converted.",
            ));
        }
        let mut raw = vec![0u8; bytes as usize];
        read_exact_at(&mut self.file, at, &mut raw)?;
        let (chunks, _) = raw.as_chunks::<4>();
        self.gt = chunks
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect();
        self.gt_index = Some(gt_index);
        self.cached_grain = None;
        Ok(())
    }
}

fn read_compressed_grain<R: Read + Seek>(
    file: &mut R,
    at: u64,
    grain_bytes: usize,
    file_len: u64,
) -> Result<Vec<u8>, Error> {
    if at.saturating_add(12) > file_len {
        return Err(Error::invalid(
            "This compressed VMDK grain is truncated and cannot be converted.",
        ));
    }
    let mut marker = [0u8; 12];
    read_exact_at(file, at, &mut marker)?;
    let size = u32::from_le_bytes(marker[8..12].try_into().unwrap()) as usize;
    if size == 0 || size > grain_bytes.saturating_add(65_536) {
        return Err(Error::invalid(
            "This compressed VMDK grain has an unsupported size.",
        ));
    }
    if at.saturating_add(12 + size as u64) > file_len {
        return Err(Error::invalid(
            "This compressed VMDK grain is truncated and cannot be converted.",
        ));
    }
    let mut compressed = vec![0u8; size];
    read_exact_at(file, at + 12, &mut compressed)?;
    let mut decoder = ZlibDecoder::new(compressed.as_slice());
    let mut out = vec![0u8; grain_bytes];
    decoder
        .read_exact(&mut out)
        .map_err(|_| Error::invalid("A compressed VMDK grain could not be decompressed."))?;
    Ok(out)
}

impl<R: Read + Seek> VirtualDisk for VmdkDisk<R> {
    fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if offset.saturating_add(buf.len() as u64) > self.virtual_size {
            return Err(Error::invalid(
                "A read went past the end of the VMDK virtual disk.",
            ));
        }
        match &mut self.inner {
            Inner::Sparse(sparse) => {
                let mut done = 0usize;
                while done < buf.len() {
                    let pos = offset + done as u64;
                    let grain_index = pos / sparse.grain_bytes;
                    let within = (pos % sparse.grain_bytes) as usize;
                    let take = (sparse.grain_bytes as usize - within).min(buf.len() - done);
                    sparse.load_grain(grain_index)?;
                    buf[done..done + take].copy_from_slice(&sparse.grain[within..within + take]);
                    done += take;
                }
                Ok(())
            }
            Inner::Flat { file, offset: base } => {
                read_exact_at(file, *base + offset, buf).map_err(Error::from)
            }
            Inner::Zero => {
                buf.fill(0);
                Ok(())
            }
        }
    }
}
