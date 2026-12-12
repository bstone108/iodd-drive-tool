use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::Write;

pub fn sparse_vmdk(disk: &[u8]) -> Vec<u8> {
    build(disk, false)
}

pub fn stream_optimized_vmdk(disk: &[u8]) -> Vec<u8> {
    build(disk, true)
}

pub fn flat_descriptor(disk: &[u8], flat_name: &str) -> (Vec<u8>, Vec<u8>) {
    let sectors = disk.len() as u64 / 512;
    let text = format!(
        "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"monolithicFlat\"\nparentFileNameHint=\"\"\n\nRW {sectors} FLAT \"{flat_name}\" 0\n"
    );
    let mut descriptor = text.into_bytes();
    descriptor.resize(512, 0);
    (descriptor, disk.to_vec())
}

pub fn split_descriptor() -> Vec<u8> {
    b"# Disk DescriptorFile\nversion=1\nparentCID=ffffffff\nRW 32 FLAT \"a-flat.vmdk\" 0\nRW 32 FLAT \"b-flat.vmdk\" 0\n"
        .to_vec()
}

pub fn differencing_descriptor() -> Vec<u8> {
    b"# Disk DescriptorFile\nversion=1\nparentCID=abcdef01\nparentFileNameHint=\"parent.vmdk\"\nRW 64 FLAT \"child-flat.vmdk\" 0\n"
        .to_vec()
}

fn build(disk: &[u8], compressed: bool) -> Vec<u8> {
    assert!(disk.len().is_multiple_of(512));
    let capacity = (disk.len() / 512) as u64;
    let grain_sectors = 8u64;
    let grains = disk.len() / 4096;
    let num_gtes = 512u32;
    let descriptor = format!(
        "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"{ctype}\"\nparentFileNameHint=\"\"\n\nRW {capacity} SPARSE \"disk.vmdk\"\n",
        ctype = if compressed {
            "streamOptimized"
        } else {
            "monolithicSparse"
        }
    );
    let mut desc = descriptor.into_bytes();
    desc.resize(512, 0);

    let mut grains_data: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut next_sector = 7u32;
    let mut gtes = vec![0u32; num_gtes as usize];
    let mut used_zero_flag = false;
    for (index, grain) in disk.chunks(4096).enumerate() {
        if grain.iter().all(|byte| *byte == 0) {
            if !compressed && !used_zero_flag {
                gtes[index] = 1;
                used_zero_flag = true;
            }
            continue;
        }
        let payload = if compressed {
            compressed_grain(index as u64 * grain_sectors, grain)
        } else {
            grain.to_vec()
        };
        let sectors = payload.len().div_ceil(512) as u32;
        gtes[index] = next_sector;
        grains_data.push((next_sector, payload));
        next_sector += sectors;
    }
    let _ = grains;

    let mut file = vec![0u8; 7 * 512];
    file[512..1024].copy_from_slice(&desc);
    file[1024..1028].copy_from_slice(&3u32.to_le_bytes());
    for (index, gte) in gtes.iter().enumerate() {
        let at = 3 * 512 + index * 4;
        file[at..at + 4].copy_from_slice(&gte.to_le_bytes());
    }
    for (_sector, payload) in grains_data {
        file.extend_from_slice(&payload);
        let pad = (512 - (file.len() % 512)) % 512;
        file.extend(std::iter::repeat_n(0, pad));
    }
    write_header(&mut file[..512], capacity, compressed, used_zero_flag);
    file
}

fn compressed_grain(lba: u64, grain: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(grain).unwrap();
    let compressed = encoder.finish().unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(&lba.to_le_bytes());
    out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

fn write_header(header: &mut [u8], capacity: u64, compressed: bool, zero_grain: bool) {
    header[0..4].copy_from_slice(b"KDMV");
    header[4..8].copy_from_slice(&1u32.to_le_bytes());
    let mut flags = 1u32;
    if zero_grain {
        flags |= 1 << 2;
    }
    if compressed {
        flags |= (1 << 16) | (1 << 17);
    }
    header[8..12].copy_from_slice(&flags.to_le_bytes());
    header[12..20].copy_from_slice(&capacity.to_le_bytes());
    header[20..28].copy_from_slice(&8u64.to_le_bytes());
    header[28..36].copy_from_slice(&1u64.to_le_bytes());
    header[36..44].copy_from_slice(&1u64.to_le_bytes());
    header[44..48].copy_from_slice(&512u32.to_le_bytes());
    header[56..64].copy_from_slice(&2u64.to_le_bytes());
    header[64..72].copy_from_slice(&7u64.to_le_bytes());
    header[73] = b'\n';
    header[74] = b' ';
    header[75] = b'\r';
    header[76] = b'\n';
    if compressed {
        header[77..79].copy_from_slice(&1u16.to_le_bytes());
    }
}
