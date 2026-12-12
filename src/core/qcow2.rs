//! QCOW2 v2 and v3 reader.
//!
//! Guest data is mapped through the active L1 and L2 tables. Unallocated and
//! zero clusters read as zeros. Standard clusters are copied from the host
//! offset. Compressed clusters use raw deflate (the spec's "zlib" type, which
//! has no zlib header) or zstd. Encrypted images, backing files, external data
//! files, extended L2 entries, and unknown incompatible features are refused.

use crate::core::error::Error;
use crate::core::virtual_disk::{read_exact_at, VirtualDisk};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

const MAGIC: [u8; 4] = *b"QFI\xfb";
const COMPRESSED: u64 = 1 << 62;
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;

#[derive(Clone, Debug)]
pub(crate) struct QcowProbe {
    pub version: u32,
    pub virtual_size: u64,
    pub readable: bool,
    pub prefix: Vec<u8>,
    pub notes: Vec<String>,
    pub error: Option<String>,
}

pub(crate) struct Qcow2Disk<R> {
    reader: R,
    version: u32,
    virtual_size: u64,
    cluster_bits: u32,
    cluster_size: u64,
    compression: Compression,
    l1: Vec<u64>,
    l2_at: Option<u64>,
    l2: Vec<u64>,
    cached_cluster: Option<u64>,
    cluster: Vec<u8>,
    file_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compression {
    Deflate,
    Zstd,
}

struct Header {
    version: u32,
    virtual_size: u64,
    cluster_bits: u32,
    l1_size: u32,
    l1_offset: u64,
    compression: Compression,
    notes: Vec<String>,
}

pub(crate) fn identify<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Option<QcowProbe>, Error> {
    if file_len < 4 {
        return Ok(None);
    }
    let mut magic = [0u8; 4];
    read_exact_at(reader, 0, &mut magic)?;
    if magic != MAGIC {
        return Ok(None);
    }
    let header = match read_header(reader, file_len) {
        Ok(header) => header,
        Err(rejected) => {
            return Ok(Some(QcowProbe {
                version: rejected.version,
                virtual_size: rejected.virtual_size,
                readable: false,
                prefix: Vec::new(),
                notes: rejected.notes,
                error: Some(rejected.message),
            }));
        }
    };
    let version = header.version;
    let virtual_size = header.virtual_size;
    let notes = header.notes.clone();
    let mut disk = match Qcow2Disk::from_header(reader, file_len, header) {
        Ok(disk) => disk,
        Err(err) => {
            return Ok(Some(QcowProbe {
                version,
                virtual_size,
                readable: false,
                prefix: Vec::new(),
                notes,
                error: Some(err.to_string()),
            }));
        }
    };
    let n = virtual_size.min(8192) as usize;
    let mut prefix = vec![0u8; n];
    if let Err(err) = disk.read_at(0, &mut prefix) {
        return Ok(Some(QcowProbe {
            version,
            virtual_size,
            readable: false,
            prefix: Vec::new(),
            notes,
            error: Some(err.to_string()),
        }));
    }
    Ok(Some(QcowProbe {
        version,
        virtual_size,
        readable: true,
        prefix,
        notes,
        error: None,
    }))
}

pub(crate) fn open(path: &Path) -> Result<Qcow2Disk<File>, Error> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let header = read_header(&mut file, file_len)
        .map_err(|rejected| Error::unsupported(rejected.message))?;
    Qcow2Disk::from_header(file, file_len, header)
}

struct Rejected {
    version: u32,
    virtual_size: u64,
    message: String,
    notes: Vec<String>,
}

fn rejected(version: u32, virtual_size: u64, message: impl Into<String>) -> Rejected {
    Rejected {
        version,
        virtual_size,
        message: message.into(),
        notes: Vec::new(),
    }
}

fn read_header<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<Header, Rejected> {
    if file_len < 72 {
        let version = read_u32_at(reader, 4).unwrap_or(0);
        let virtual_size = read_u64_at(reader, 24).unwrap_or(0);
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 image is truncated and cannot be converted.",
        ));
    }
    let mut buf = [0u8; 112];
    let want = usize::try_from(file_len.min(112)).unwrap_or(72);
    if read_exact_at(reader, 0, &mut buf[..want]).is_err() {
        return Err(rejected(
            0,
            0,
            "This QCOW2 image is truncated and cannot be converted.",
        ));
    }
    let version = u32::from_be_bytes(buf[4..8].try_into().unwrap());
    let virtual_size = u64::from_be_bytes(buf[24..32].try_into().unwrap());
    if version != 2 && version != 3 {
        return Err(rejected(
            version,
            virtual_size,
            format!("QCOW2 version {version} is not supported yet."),
        ));
    }
    let backing_offset = u64::from_be_bytes(buf[8..16].try_into().unwrap());
    let backing_size = u32::from_be_bytes(buf[16..20].try_into().unwrap());
    if backing_offset != 0 || backing_size != 0 {
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 image depends on an external backing file, which this tool does not read.",
        ));
    }
    let crypt = u32::from_be_bytes(buf[32..36].try_into().unwrap());
    if crypt != 0 {
        return Err(rejected(
            version,
            virtual_size,
            format!("This QCOW2 v{version} image is encrypted and cannot be converted."),
        ));
    }
    let cluster_bits = u32::from_be_bytes(buf[20..24].try_into().unwrap());
    if !(9..=21).contains(&cluster_bits) {
        return Err(rejected(
            version,
            virtual_size,
            format!(
                "This QCOW2 image uses a cluster size (2^{cluster_bits}) that is not supported."
            ),
        ));
    }
    if virtual_size == 0 || !virtual_size.is_multiple_of(512) {
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 virtual disk size is not a positive multiple of 512 bytes.",
        ));
    }
    let mut notes = Vec::new();
    let mut compression = Compression::Deflate;
    if version >= 3 {
        if file_len < 104 {
            return Err(rejected(
                version,
                virtual_size,
                "This QCOW2 v3 header is truncated and cannot be converted.",
            ));
        }
        let incompatible = u64::from_be_bytes(buf[72..80].try_into().unwrap());
        if incompatible & (1 << 0) != 0 {
            notes.push(
                "The QCOW2 dirty bit is set. Guest data is still read from the L1 and L2 tables."
                    .to_string(),
            );
        }
        if incompatible & (1 << 1) != 0 {
            return Err(rejected(
                version,
                virtual_size,
                "This QCOW2 image is marked corrupt and cannot be converted.",
            ));
        }
        if incompatible & (1 << 2) != 0 {
            return Err(rejected(
                version,
                virtual_size,
                "This QCOW2 image stores its data in an external data file, which this tool does not read.",
            ));
        }
        if incompatible & (1 << 4) != 0 {
            return Err(rejected(
                version,
                virtual_size,
                "This QCOW2 image uses extended L2 entries, which are not supported yet.",
            ));
        }
        if incompatible & !0b1_1111 != 0 {
            return Err(rejected(
                version,
                virtual_size,
                "This QCOW2 image uses incompatible features this tool does not support.",
            ));
        }
        let header_length = u32::from_be_bytes(buf[100..104].try_into().unwrap());
        if incompatible & (1 << 3) != 0 {
            if header_length <= 104 || file_len <= 104 {
                return Err(rejected(
                    version,
                    virtual_size,
                    "This QCOW2 image names a compression type the header does not contain.",
                ));
            }
            match buf[104] {
                1 => compression = Compression::Zstd,
                other => {
                    return Err(rejected(
                        version,
                        virtual_size,
                        format!(
                            "This QCOW2 image uses compression type {other}, which is not supported yet."
                        ),
                    ));
                }
            }
        }
    }
    let l1_size = u32::from_be_bytes(buf[36..40].try_into().unwrap());
    let l1_offset = u64::from_be_bytes(buf[40..48].try_into().unwrap());
    if l1_size == 0 || l1_size > 1_000_000 {
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 L1 table does not cover the virtual disk.",
        ));
    }
    let cluster_size = 1u64 << cluster_bits;
    let l2_entries = cluster_size / 8;
    let clusters = virtual_size.div_ceil(cluster_size);
    if u64::from(l1_size) < clusters.div_ceil(l2_entries) {
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 L1 table does not cover the virtual disk.",
        ));
    }
    let l1_bytes = u64::from(l1_size).saturating_mul(8);
    if l1_offset.saturating_add(l1_bytes) > file_len || l1_offset % cluster_size != 0 {
        return Err(rejected(
            version,
            virtual_size,
            "This QCOW2 L1 table is truncated or misaligned and cannot be converted.",
        ));
    }
    Ok(Header {
        version,
        virtual_size,
        cluster_bits,
        l1_size,
        l1_offset,
        compression,
        notes,
    })
}

fn read_u32_at<R: Read + Seek>(reader: &mut R, offset: u64) -> Option<u32> {
    let mut buf = [0u8; 4];
    read_exact_at(reader, offset, &mut buf).ok()?;
    Some(u32::from_be_bytes(buf))
}

fn read_u64_at<R: Read + Seek>(reader: &mut R, offset: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    read_exact_at(reader, offset, &mut buf).ok()?;
    Some(u64::from_be_bytes(buf))
}

impl<R: Read + Seek> Qcow2Disk<R> {
    fn from_header(mut reader: R, file_len: u64, header: Header) -> Result<Self, Error> {
        let l1_bytes = usize::try_from(u64::from(header.l1_size) * 8).unwrap_or(usize::MAX);
        let mut raw = vec![0u8; l1_bytes];
        read_exact_at(&mut reader, header.l1_offset, &mut raw).map_err(|_| {
            Error::invalid("This QCOW2 L1 table is truncated and cannot be converted.")
        })?;
        let mut l1 = Vec::with_capacity(header.l1_size as usize);
        let (chunks, _) = raw.as_chunks::<8>();
        for chunk in chunks {
            l1.push(u64::from_be_bytes(*chunk));
        }
        let cluster_size = 1u64 << header.cluster_bits;
        Ok(Self {
            reader,
            version: header.version,
            virtual_size: header.virtual_size,
            cluster_bits: header.cluster_bits,
            cluster_size,
            compression: header.compression,
            l1,
            l2_at: None,
            l2: Vec::new(),
            cached_cluster: None,
            cluster: vec![0u8; cluster_size as usize],
            file_len,
        })
    }

    fn load_cluster(&mut self, index: u64) -> Result<(), Error> {
        if self.cached_cluster == Some(index) {
            return Ok(());
        }
        let l2_entries = self.cluster_size / 8;
        let l1_index = index / l2_entries;
        let l2_index = index % l2_entries;
        let Some(l1_entry) = self.l1.get(l1_index as usize).copied() else {
            self.cluster.fill(0);
            self.cached_cluster = Some(index);
            return Ok(());
        };
        let l2_offset = l1_entry & OFFSET_MASK;
        if l2_offset == 0 {
            self.cluster.fill(0);
            self.cached_cluster = Some(index);
            return Ok(());
        }
        if self.l2_at != Some(l1_index) {
            self.read_l2(l1_index, l2_offset)?;
        }
        let entry = self
            .l2
            .get(l2_index as usize)
            .copied()
            .ok_or_else(|| Error::invalid("This QCOW2 L2 table is truncated."))?;
        if entry & COMPRESSED != 0 {
            self.cluster = inflate_compressed(
                &mut self.reader,
                entry,
                self.cluster_bits,
                self.cluster_size as usize,
                self.compression,
                self.file_len,
            )?;
        } else if (self.version >= 3 && entry & 1 == 1) || (entry & OFFSET_MASK) == 0 {
            self.cluster.fill(0);
        } else {
            let host = entry & OFFSET_MASK;
            if host.saturating_add(self.cluster_size) > self.file_len {
                return Err(Error::invalid(
                    "This QCOW2 cluster is truncated and cannot be converted.",
                ));
            }
            read_exact_at(&mut self.reader, host, &mut self.cluster).map_err(|_| {
                Error::invalid("This QCOW2 cluster is truncated and cannot be converted.")
            })?;
        }
        self.cached_cluster = Some(index);
        Ok(())
    }

    fn read_l2(&mut self, l1_index: u64, l2_offset: u64) -> Result<(), Error> {
        if l2_offset.saturating_add(self.cluster_size) > self.file_len {
            return Err(Error::invalid(
                "This QCOW2 L2 table is truncated and cannot be converted.",
            ));
        }
        let mut raw = vec![0u8; self.cluster_size as usize];
        read_exact_at(&mut self.reader, l2_offset, &mut raw).map_err(|_| {
            Error::invalid("This QCOW2 L2 table is truncated and cannot be converted.")
        })?;
        self.l2.clear();
        let (chunks, _) = raw.as_chunks::<8>();
        for chunk in chunks {
            self.l2.push(u64::from_be_bytes(*chunk));
        }
        self.l2_at = Some(l1_index);
        self.cached_cluster = None;
        Ok(())
    }
}

impl<R: Read + Seek> VirtualDisk for Qcow2Disk<R> {
    fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        if offset.saturating_add(buf.len() as u64) > self.virtual_size {
            return Err(Error::invalid(
                "A read went past the end of the QCOW2 virtual disk.",
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = pos / self.cluster_size;
            let within = (pos % self.cluster_size) as usize;
            let take = (self.cluster_size as usize - within).min(buf.len() - done);
            self.load_cluster(index)?;
            buf[done..done + take].copy_from_slice(&self.cluster[within..within + take]);
            done += take;
        }
        Ok(())
    }
}

fn inflate_compressed<R: Read + Seek>(
    reader: &mut R,
    entry: u64,
    cluster_bits: u32,
    cluster_size: usize,
    compression: Compression,
    file_len: u64,
) -> Result<Vec<u8>, Error> {
    let x = 62 - (cluster_bits - 8);
    let host_offset = entry & ((1u64 << x) - 1);
    let additional = (entry >> x) & ((1u64 << (cluster_bits - 8)) - 1);
    let sectors = additional.saturating_add(1);
    let sector_base = host_offset & !511;
    let end = sector_base.saturating_add(sectors.saturating_mul(512));
    if end < host_offset || host_offset >= file_len {
        return Err(Error::invalid(
            "A QCOW2 compressed cluster points outside the file.",
        ));
    }
    let comp_len = usize::try_from(end - host_offset).unwrap_or(usize::MAX);
    if comp_len == 0 || comp_len > cluster_size.saturating_mul(2).saturating_add(65_536) {
        return Err(Error::invalid(
            "A QCOW2 compressed cluster has an unsupported size.",
        ));
    }
    let mut compressed = vec![0u8; comp_len];
    let available = usize::try_from(file_len - host_offset).unwrap_or(0);
    let n = comp_len.min(available);
    read_exact_at(reader, host_offset, &mut compressed[..n]).map_err(|_| {
        Error::invalid("A QCOW2 compressed cluster is truncated and cannot be converted.")
    })?;
    match compression {
        Compression::Deflate => inflate_deflate(&compressed[..n], cluster_size),
        Compression::Zstd => inflate_zstd(&compressed[..n], cluster_size),
    }
}

fn inflate_deflate(data: &[u8], cluster_size: usize) -> Result<Vec<u8>, Error> {
    if let Ok(out) = read_decoder(DeflateDecoder::new(data), cluster_size) {
        return Ok(out);
    }
    read_decoder(ZlibDecoder::new(data), cluster_size)
        .map_err(|_| Error::invalid("A QCOW2 compressed cluster could not be decompressed."))
}

fn inflate_zstd(data: &[u8], cluster_size: usize) -> Result<Vec<u8>, Error> {
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(data)
        .map_err(|_| Error::invalid("A QCOW2 zstd cluster could not be decompressed."))?;
    let mut out = vec![0u8; cluster_size];
    decoder
        .read_exact(&mut out)
        .map_err(|_| Error::invalid("A QCOW2 zstd cluster could not be decompressed."))?;
    Ok(out)
}

fn read_decoder<D: Read>(mut decoder: D, cluster_size: usize) -> std::io::Result<Vec<u8>> {
    let mut out = vec![0u8; cluster_size];
    decoder.read_exact(&mut out)?;
    Ok(out)
}
