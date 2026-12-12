const ORACLE: &[u8] = b"<<< Oracle VM VirtualBox Disk Image >>>\n";

pub fn vdi_disk(disk: &[u8]) -> Vec<u8> {
    build(disk, false)
}

pub fn vdi_differencing(disk: &[u8]) -> Vec<u8> {
    build(disk, true)
}

fn build(disk: &[u8], differencing: bool) -> Vec<u8> {
    let block_size = 4096u32;
    let blocks = (disk.len() / block_size as usize) as u32;
    let mut map = vec![0u32; blocks as usize];
    let mut allocated = 0u32;
    let mut data = Vec::new();
    let mut used_zero = false;
    for (index, block) in disk.chunks(block_size as usize).enumerate() {
        if block.iter().all(|byte| *byte == 0) {
            map[index] = if !used_zero {
                used_zero = true;
                0xffff_fffe
            } else {
                0xffff_ffff
            };
            continue;
        }
        map[index] = allocated;
        allocated += 1;
        data.extend_from_slice(block);
    }
    let blocks_offset = 512u32;
    let data_offset = 4096u32;
    let mut file = vec![0u8; data_offset as usize + data.len()];
    let mut text = [0u8; 64];
    text[..ORACLE.len()].copy_from_slice(ORACLE);
    file[..64].copy_from_slice(&text);
    file[64..68].copy_from_slice(&0xbeda107fu32.to_le_bytes());
    file[68..72].copy_from_slice(&0x0001_0001u32.to_le_bytes());
    let header = &mut file[72..472];
    header[0..4].copy_from_slice(&400u32.to_le_bytes());
    let image_type = if differencing { 3u32 } else { 1 };
    header[4..8].copy_from_slice(&image_type.to_le_bytes());
    header[268..272].copy_from_slice(&blocks_offset.to_le_bytes());
    header[272..276].copy_from_slice(&data_offset.to_le_bytes());
    header[296..304].copy_from_slice(&(disk.len() as u64).to_le_bytes());
    header[304..308].copy_from_slice(&block_size.to_le_bytes());
    header[312..316].copy_from_slice(&blocks.to_le_bytes());
    header[316..320].copy_from_slice(&allocated.to_le_bytes());
    if differencing {
        header[368] = 0x11;
    }
    for (index, entry) in map.iter().enumerate() {
        let at = blocks_offset as usize + index * 4;
        file[at..at + 4].copy_from_slice(&entry.to_le_bytes());
    }
    file[data_offset as usize..].copy_from_slice(&data);
    file
}
