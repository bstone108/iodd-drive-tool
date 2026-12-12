use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::io::Write;

#[derive(Clone, Copy)]
pub enum QcowFault {
    Encrypted,
    BackingFile,
    ExternalData,
    ExtendedL2,
}

/// QCOW2 image of `disk`. The first non-zero cluster is raw-deflate compressed,
/// one all-zero cluster uses the v3 zero flag, and other zero clusters are
/// unallocated.
pub fn qcow2_disk(version: u32, disk: &[u8]) -> Vec<u8> {
    encode(version, disk, ClusterPlan::Mixed, None)
}

pub fn qcow2_zstd_disk() -> (Vec<u8>, Vec<u8>) {
    let raw: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
    let frame = include_bytes!("zstd_cluster.bin");
    let image = encode(3, &raw, ClusterPlan::Zstd, Some(frame));
    (image, raw)
}

pub fn qcow2_header(fault: QcowFault) -> Vec<u8> {
    let mut header = vec![0u8; 4096];
    write_header(
        &mut header,
        HeaderSpec {
            version: 3,
            virtual_size: 32_768,
            cluster_bits: 12,
            l1_size: 1,
            l1_offset: 4096,
            incompatible: 0,
            header_length: 104,
            compression: None,
        },
    );
    match fault {
        QcowFault::Encrypted => header[32..36].copy_from_slice(&1u32.to_be_bytes()),
        QcowFault::BackingFile => {
            header[8..16].copy_from_slice(&4096u64.to_be_bytes());
            header[16..20].copy_from_slice(&4u32.to_be_bytes());
        }
        QcowFault::ExternalData => {
            header[72..80].copy_from_slice(&(1u64 << 2).to_be_bytes());
        }
        QcowFault::ExtendedL2 => {
            header[72..80].copy_from_slice(&(1u64 << 4).to_be_bytes());
        }
    }
    header
}

enum ClusterPlan {
    Mixed,
    Zstd,
}

fn encode(version: u32, disk: &[u8], plan: ClusterPlan, zstd: Option<&[u8]>) -> Vec<u8> {
    let cluster_bits = 12u32;
    let cluster_size = 4096usize;
    assert!(disk.len().is_multiple_of(cluster_size));
    let guests = disk.len() / cluster_size;
    let mut file = vec![0u8; cluster_size * 3];
    let mut l2 = vec![0u64; cluster_size / 8];
    let mut compressed = false;
    let mut zero_flag = false;
    for (index, cluster) in disk.chunks(cluster_size).enumerate() {
        let blank = cluster.iter().all(|byte| *byte == 0);
        if blank {
            if version >= 3 && !zero_flag {
                l2[index] = 1;
                zero_flag = true;
            }
            continue;
        }
        let use_zstd = matches!(plan, ClusterPlan::Zstd);
        if use_zstd {
            let frame = zstd.expect("zstd frame");
            l2[index] = place_compressed(&mut file, cluster_bits, frame);
        } else if !compressed {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(cluster).unwrap();
            let bytes = encoder.finish().unwrap();
            l2[index] = place_compressed(&mut file, cluster_bits, &bytes);
            compressed = true;
        } else {
            let host = align(file.len(), cluster_size);
            file.resize(host, 0);
            l2[index] = host as u64;
            file.extend_from_slice(cluster);
        }
    }
    let _ = guests;
    for (index, entry) in l2.iter().enumerate() {
        let at = cluster_size * 2 + index * 8;
        file[at..at + 8].copy_from_slice(&entry.to_be_bytes());
    }
    let l1 = 8192u64 | (1u64 << 63);
    file[cluster_size..cluster_size + 8].copy_from_slice(&l1.to_be_bytes());
    let incompatible = if matches!(plan, ClusterPlan::Zstd) {
        1 << 3
    } else {
        0
    };
    let header_len = if matches!(plan, ClusterPlan::Zstd) {
        112
    } else {
        104
    };
    let compression = if matches!(plan, ClusterPlan::Zstd) {
        Some(1)
    } else {
        None
    };
    write_header(
        &mut file,
        HeaderSpec {
            version,
            virtual_size: disk.len() as u64,
            cluster_bits,
            l1_size: 1,
            l1_offset: cluster_size as u64,
            incompatible,
            header_length: header_len,
            compression,
        },
    );
    file
}

struct HeaderSpec {
    version: u32,
    virtual_size: u64,
    cluster_bits: u32,
    l1_size: u32,
    l1_offset: u64,
    incompatible: u64,
    header_length: u32,
    compression: Option<u8>,
}

fn place_compressed(file: &mut Vec<u8>, cluster_bits: u32, compressed: &[u8]) -> u64 {
    let host = align(file.len(), 512);
    file.resize(host, 0);
    file.extend_from_slice(compressed);
    let sectors = compressed.len().div_ceil(512);
    let x = 62 - (cluster_bits - 8);
    let additional = (sectors - 1) as u64;
    (host as u64) | (additional << x) | (1u64 << 62)
}

fn write_header(buf: &mut [u8], spec: HeaderSpec) {
    buf[0..4].copy_from_slice(&0x5146_49fbu32.to_be_bytes());
    buf[4..8].copy_from_slice(&spec.version.to_be_bytes());
    buf[20..24].copy_from_slice(&spec.cluster_bits.to_be_bytes());
    buf[24..32].copy_from_slice(&spec.virtual_size.to_be_bytes());
    buf[36..40].copy_from_slice(&spec.l1_size.to_be_bytes());
    buf[40..48].copy_from_slice(&spec.l1_offset.to_be_bytes());
    buf[48..56].copy_from_slice(&(u64::from(spec.cluster_bits)).to_be_bytes());
    buf[56..60].copy_from_slice(&1u32.to_be_bytes());
    if spec.version >= 3 {
        buf[72..80].copy_from_slice(&spec.incompatible.to_be_bytes());
        buf[96..100].copy_from_slice(&4u32.to_be_bytes());
        buf[100..104].copy_from_slice(&spec.header_length.to_be_bytes());
        if let Some(kind) = spec.compression {
            buf[104] = kind;
        }
    }
}

fn align(value: usize, boundary: usize) -> usize {
    value.div_ceil(boundary) * boundary
}
