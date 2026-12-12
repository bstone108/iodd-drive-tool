//! A small but real FAT12 volume with two files.

pub const README: &[u8] = b"iodd-drive-tool payload README\n";
pub const NOTES: &[u8] = b"second-file-notes-ok\n";

/// 64 sectors. The boot sector, both files, and a tail marker are non-zero.
pub fn sample_disk() -> Vec<u8> {
    let mut disk = vec![0u8; 64 * 512];
    write_boot(&mut disk);
    let mut fat = [0u8; 512];
    fat12_set(&mut fat, 0, 0xFF8);
    fat12_set(&mut fat, 1, 0xFFF);
    fat12_set(&mut fat, 2, 0xFFF);
    fat12_set(&mut fat, 3, 0xFFF);
    disk[512..1024].copy_from_slice(&fat);
    disk[1024..1536].copy_from_slice(&fat);
    write_dir(&mut disk[1536..2048]);
    disk[2048..2048 + README.len()].copy_from_slice(README);
    disk[2560..2560 + NOTES.len()].copy_from_slice(NOTES);
    disk[63 * 512..63 * 512 + 11].copy_from_slice(b"TAIL-MARKER");
    disk
}

fn write_boot(disk: &mut [u8]) {
    disk[0] = 0xEB;
    disk[1] = 0x3C;
    disk[2] = 0x90;
    disk[3..11].copy_from_slice(b"MSDOS5.0");
    disk[11] = 0x00;
    disk[12] = 0x02;
    disk[13] = 1;
    disk[14] = 1;
    disk[16] = 2;
    disk[17] = 16;
    disk[19] = 64;
    disk[21] = 0xF8;
    disk[22] = 1;
    disk[24] = 32;
    disk[26] = 2;
    disk[38] = 0x29;
    disk[43..54].copy_from_slice(b"IODDTEST   ");
    disk[54..62].copy_from_slice(b"FAT12   ");
    disk[510] = 0x55;
    disk[511] = 0xAA;
}

fn write_dir(root: &mut [u8]) {
    let mut entry = [0u8; 32];
    entry[0..11].copy_from_slice(b"README  TXT");
    entry[11] = 0x20;
    entry[26] = 2;
    entry[28..32].copy_from_slice(&(README.len() as u32).to_le_bytes());
    root[0..32].copy_from_slice(&entry);
    entry[0..11].copy_from_slice(b"NOTES   TXT");
    entry[26] = 3;
    entry[28..32].copy_from_slice(&(NOTES.len() as u32).to_le_bytes());
    root[32..64].copy_from_slice(&entry);
}

fn fat12_set(fat: &mut [u8], index: usize, value: u16) {
    let offset = index + index / 2;
    if index.is_multiple_of(2) {
        fat[offset] = (value & 0xff) as u8;
        fat[offset + 1] = (fat[offset + 1] & 0xF0) | ((value >> 8) & 0x0f) as u8;
    } else {
        fat[offset] = (fat[offset] & 0x0f) | (((value & 0x0f) as u8) << 4);
        fat[offset + 1] = (value >> 4) as u8;
    }
}
