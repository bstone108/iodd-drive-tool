/// 1 MiB.
pub const MIB: u64 = 1024 * 1024;

/// 1 GiB.
pub const GIB: u64 = 1024 * 1024 * 1024;

/// Smallest hard-disk or flash image. Floppies are the one exception.
pub const MIN_DISK_BYTES: u64 = MIB;

/// Largest virtual disk this tool will put in a VHD footer.
///
/// Microsoft's fixed/dynamic VHD ceiling, expressed as a binary GiB quantity.
pub const MAX_DISK_BYTES: u64 = 2040 * GIB;

/// FAT volumes cannot store a file of this size or larger.
pub const FAT_MAX_FILE_BYTES: u64 = 4 * GIB;

/// iODD shows at most this many entries in one folder.
pub const FOLDER_LIMIT: usize = 32;

/// 1.44 MB 3.5-inch floppy: 80 cylinders, 2 heads, 18 sectors, 512 bytes.
pub const FLOPPY_144_BYTES: u64 = 1_474_560;

/// Sequential write size for zero-fill and copy.
pub const CHUNK_BYTES: usize = 8 * 1024 * 1024;

pub const SECTOR_BYTES: u64 = 512;
