pub fn vhdx_disk(disk: &[u8]) -> Vec<u8> {
    build(disk, 0, [0u8; 16])
}

pub fn vhdx_with_parent(disk: &[u8]) -> Vec<u8> {
    build(disk, 2, [0u8; 16])
}

pub fn vhdx_with_log(disk: &[u8]) -> Vec<u8> {
    let mut guid = [0u8; 16];
    guid[0] = 1;
    build(disk, 0, guid)
}

fn build(disk: &[u8], file_flags: u32, log_guid: [u8; 16]) -> Vec<u8> {
    let block_size = 1024 * 1024u32;
    let payload_at = 1024 * 1024u64;
    let mut file = vec![0u8; payload_at as usize + block_size as usize];
    file[..8].copy_from_slice(b"vhdxfile");
    let mut header = [0u8; 4096];
    header[0..4].copy_from_slice(b"head");
    header[8..16].copy_from_slice(&2u64.to_le_bytes());
    header[48..64].copy_from_slice(&log_guid);
    header[66..68].copy_from_slice(&1u16.to_le_bytes());
    let sum = crc32c(&header);
    header[4..8].copy_from_slice(&sum.to_le_bytes());
    file[128 * 1024..128 * 1024 + 4096].copy_from_slice(&header);
    // Header 1 is present but its checksum does not match, so it is ignored.
    file[64 * 1024..64 * 1024 + 4].copy_from_slice(b"head");
    file[64 * 1024 + 4..64 * 1024 + 8].copy_from_slice(&0xdead_beefu32.to_le_bytes());

    let metadata_at = 320 * 1024;
    let bat_at = 384 * 1024;
    let mut region = vec![0u8; 64 * 1024];
    region[0..4].copy_from_slice(b"regi");
    region[8..12].copy_from_slice(&2u32.to_le_bytes());
    write_region(
        &mut region[16..48],
        guid(
            0x2dc27766,
            0xf623,
            0x4200,
            [0x9d, 0x64, 0x11, 0x5e, 0x9b, 0xfd, 0x4a, 0x08],
        ),
        bat_at,
        64 * 1024,
    );
    write_region(
        &mut region[48..80],
        guid(
            0x8b7ca206,
            0x4790,
            0x4b9a,
            [0xb8, 0xfe, 0x57, 0x5f, 0x05, 0x0f, 0x88, 0x6e],
        ),
        metadata_at as u64,
        64 * 1024,
    );
    let region_sum = crc32c(&region);
    region[4..8].copy_from_slice(&region_sum.to_le_bytes());
    file[192 * 1024..192 * 1024 + region.len()].copy_from_slice(&region);
    file[256 * 1024..256 * 1024 + region.len()].copy_from_slice(&region);

    let mut meta = vec![0u8; 64 * 1024];
    meta[0..8].copy_from_slice(b"metadata");
    meta[10..12].copy_from_slice(&2u16.to_le_bytes());
    write_meta_entry(
        &mut meta[32..64],
        guid(
            0xcaa16737,
            0xfa36,
            0x4d43,
            [0xb3, 0xb6, 0x33, 0xf0, 0xaa, 0x44, 0xe7, 0x6b],
        ),
        256,
        8,
    );
    write_meta_entry(
        &mut meta[64..96],
        guid(
            0x2fa54224,
            0xcd1b,
            0x4876,
            [0xb2, 0x11, 0x5d, 0xbe, 0xd8, 0x3b, 0xf4, 0xb8],
        ),
        264,
        8,
    );
    meta[256..260].copy_from_slice(&block_size.to_le_bytes());
    meta[260..264].copy_from_slice(&file_flags.to_le_bytes());
    meta[264..272].copy_from_slice(&(disk.len() as u64).to_le_bytes());
    file[metadata_at..metadata_at + meta.len()].copy_from_slice(&meta);

    let entry = payload_at | 6;
    file[bat_at as usize..bat_at as usize + 8].copy_from_slice(&entry.to_le_bytes());
    file[payload_at as usize..payload_at as usize + disk.len()].copy_from_slice(disk);
    file
}

fn write_region(slot: &mut [u8], guid: [u8; 16], offset: u64, length: u32) {
    slot[0..16].copy_from_slice(&guid);
    slot[16..24].copy_from_slice(&offset.to_le_bytes());
    slot[24..28].copy_from_slice(&length.to_le_bytes());
    slot[28..32].copy_from_slice(&1u32.to_le_bytes());
}

fn write_meta_entry(slot: &mut [u8], guid: [u8; 16], offset: u32, length: u32) {
    slot[0..16].copy_from_slice(&guid);
    slot[16..20].copy_from_slice(&offset.to_le_bytes());
    slot[20..24].copy_from_slice(&length.to_le_bytes());
    slot[24..28].copy_from_slice(&6u32.to_le_bytes());
}

fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&data1.to_le_bytes());
    out[4..6].copy_from_slice(&data2.to_le_bytes());
    out[6..8].copy_from_slice(&data3.to_le_bytes());
    out[8..16].copy_from_slice(&data4);
    out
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
