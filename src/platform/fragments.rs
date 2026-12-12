//! Fragment counts.
//!
//! Windows uses `FSCTL_GET_RETRIEVAL_POINTERS`, Linux uses `FS_IOC_FIEMAP`,
//! and macOS uses `F_LOG2PHYS_EXT`. The parsers below are pure so the layout
//! can be tested without those ioctls.

use crate::core::error::Error;
use std::fs::File;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtentReport {
    pub extents: u32,
    pub contiguous: bool,
    pub sparse: bool,
    pub file_bytes: u64,
    pub allocated_bytes: u64,
}

impl ExtentReport {
    pub fn summary(&self) -> String {
        if self.sparse {
            format!(
                "Sparse file ({} extents). iODD needs a fully allocated image.",
                self.extents.max(1)
            )
        } else if self.contiguous {
            "Contiguous (1 extent) ✓".to_string()
        } else {
            format!("Fragmented ({} extents)", self.extents)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetrievedExtent {
    pub start_vcn: i64,
    pub next_vcn: i64,
    pub lcn: i64,
}

pub fn summarize_extents(
    extents: &[RetrievedExtent],
    file_bytes: u64,
    allocated_bytes: u64,
) -> ExtentReport {
    let holes = extents.iter().any(|extent| extent.lcn < 0);
    let allocated = extents.iter().filter(|extent| extent.lcn >= 0).count() as u32;
    let covers = extents.len() == 1
        && extents[0].start_vcn == 0
        && extents[0].lcn >= 0
        && extents[0].next_vcn > extents[0].start_vcn;
    let sparse = holes || (file_bytes > 4096 && allocated_bytes + 4096 < file_bytes);
    let contiguous = !sparse
        && (file_bytes == 0 || (allocated <= 1 && covers) || (allocated == 0 && file_bytes == 0));
    let extents = if contiguous {
        1
    } else {
        allocated.max(if sparse { 1 } else { 0 })
    };
    ExtentReport {
        extents,
        contiguous,
        sparse,
        file_bytes,
        allocated_bytes,
    }
}

/// `true` when allocated clusters form one run and the file has no holes.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn single_allocated_extent(extents: &[RetrievedExtent]) -> bool {
    if extents.iter().any(|extent| extent.lcn < 0) {
        return false;
    }
    let mut runs: Vec<(i64, i64)> = extents
        .iter()
        .filter(|extent| extent.lcn >= 0 && extent.next_vcn > extent.start_vcn)
        .map(|extent| (extent.lcn, extent.next_vcn - extent.start_vcn))
        .collect();
    if runs.is_empty() {
        return false;
    }
    runs.sort_by_key(|run| run.0);
    let mut end = runs[0].0 + runs[0].1;
    for (start, len) in runs.iter().skip(1) {
        if *start != end {
            return false;
        }
        end += len;
    }
    true
}

/// `FSCTL_GET_RETRIEVAL_POINTERS` output: count at 0, starting VCN at 8,
/// then `next_vcn`/`lcn` pairs at offset 16. Little-endian.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_retrieval_pointers(buf: &[u8]) -> Result<Vec<RetrievedExtent>, Error> {
    if buf.len() < 16 {
        return Err(Error::invalid("Retrieval pointer buffer is too small."));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().expect("4 bytes")) as usize;
    let mut start = i64::from_le_bytes(buf[8..16].try_into().expect("8 bytes"));
    let mut extents = Vec::with_capacity(count);
    let mut offset = 16usize;
    for _ in 0..count {
        if offset + 16 > buf.len() {
            break;
        }
        let next = i64::from_le_bytes(buf[offset..offset + 8].try_into().expect("8 bytes"));
        let lcn = i64::from_le_bytes(buf[offset + 8..offset + 16].try_into().expect("8 bytes"));
        extents.push(RetrievedExtent {
            start_vcn: start,
            next_vcn: next,
            lcn,
        });
        start = next;
        offset += 16;
    }
    Ok(extents)
}

/// Windows volume bitmap: bit 1 is allocated, bit 0 is free, least-significant
/// bit in each byte first.
#[derive(Clone, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct FreeRunCursor {
    need: u64,
    index: u64,
    run_start: u64,
    run_len: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl FreeRunCursor {
    pub fn new(need: u64) -> Self {
        Self {
            need,
            index: 0,
            run_start: 0,
            run_len: 0,
        }
    }

    pub fn push_bits(&mut self, bitmap: &[u8], valid_bits: u64) -> Option<u64> {
        let mut seen = 0u64;
        while seen < valid_bits {
            let bit_index = seen;
            let allocated = bitmap
                .get((bit_index / 8) as usize)
                .is_some_and(|byte| byte & (1u8 << (bit_index % 8)) != 0);
            if !allocated {
                if self.run_len == 0 {
                    self.run_start = self.index;
                }
                self.run_len += 1;
                if self.run_len >= self.need {
                    return Some(self.run_start);
                }
            } else {
                self.run_len = 0;
            }
            self.index += 1;
            seen += 1;
        }
        None
    }
}

pub fn extent_report(path: &Path) -> Result<ExtentReport, Error> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let file_bytes = meta.len();
    #[cfg(unix)]
    let allocated_bytes = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    };
    #[cfg(not(unix))]
    let allocated_bytes = file_bytes;

    platform_extents(&file, path, file_bytes, allocated_bytes)
}

fn platform_extents(
    file: &File,
    path: &Path,
    file_bytes: u64,
    allocated_bytes: u64,
) -> Result<ExtentReport, Error> {
    #[cfg(target_os = "linux")]
    {
        let _ = path;
        extent_report_linux(file, file_bytes, allocated_bytes)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = path;
        extent_report_macos(file, file_bytes, allocated_bytes)
    }
    #[cfg(windows)]
    {
        let _ = (file, allocated_bytes);
        extent_report_windows(path, file_bytes, allocated_bytes)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (file, path);
        Ok(ExtentReport {
            extents: 1,
            contiguous: true,
            sparse: false,
            file_bytes,
            allocated_bytes,
        })
    }
}

#[cfg(target_os = "linux")]
fn extent_report_linux(
    file: &File,
    file_bytes: u64,
    allocated_bytes: u64,
) -> Result<ExtentReport, Error> {
    use std::os::unix::io::AsRawFd;
    const FIEMAP_FLAG_SYNC: u32 = 1;
    const FIEMAP_EXTENT_LAST: u32 = 1;
    const BATCH: usize = 128;

    #[repr(C)]
    struct FiemapHeader {
        fm_start: u64,
        fm_length: u64,
        fm_flags: u32,
        fm_mapped_extents: u32,
        fm_extent_count: u32,
        fm_reserved: u32,
    }
    #[repr(C)]
    struct FiemapExtent {
        fe_logical: u64,
        fe_physical: u64,
        fe_length: u64,
        fe_reserved64: [u64; 2],
        fe_flags: u32,
        fe_reserved: [u32; 3],
    }
    #[repr(C)]
    struct FiemapBuf {
        header: FiemapHeader,
        extents: [FiemapExtent; BATCH],
    }

    if file_bytes == 0 {
        return Ok(summarize_extents(&[], 0, allocated_bytes));
    }
    let fd = file.as_raw_fd();
    let mut logical = Vec::new();
    let mut start = 0u64;
    for _ in 0..64 {
        let mut buf = FiemapBuf {
            header: FiemapHeader {
                fm_start: start,
                fm_length: u64::MAX - start,
                fm_flags: FIEMAP_FLAG_SYNC,
                fm_mapped_extents: 0,
                fm_extent_count: BATCH as u32,
                fm_reserved: 0,
            },
            extents: unsafe { std::mem::zeroed() },
        };
        let request = fiemap_ioctl();
        // SAFETY: `buf` is a writable FIEMAP request for this open descriptor.
        let rc = unsafe { libc::ioctl(fd, request, &mut buf) };
        if rc < 0 {
            return Err(Error::unsupported(format!(
                "Fragment query is not available on this filesystem ({}).",
                std::io::Error::last_os_error()
            )));
        }
        let mapped = buf.header.fm_mapped_extents as usize;
        if mapped == 0 {
            break;
        }
        let mut last_end = start;
        let mut finished = false;
        for extent in buf.extents.iter().take(mapped) {
            logical.push((extent.fe_logical, extent.fe_length));
            last_end = extent.fe_logical.saturating_add(extent.fe_length);
            if extent.fe_flags & FIEMAP_EXTENT_LAST != 0 {
                finished = true;
            }
        }
        if finished || last_end >= file_bytes || last_end <= start {
            break;
        }
        start = last_end;
    }
    let sparse_from_map = logical
        .iter()
        .map(|(_, length)| *length)
        .fold(0u64, |sum, length| sum.saturating_add(length))
        + 4096
        < file_bytes;
    let contiguous =
        logical.len() == 1 && logical[0].0 == 0 && logical[0].1 >= file_bytes && !sparse_from_map;
    let sparse = sparse_from_map || (file_bytes > 4096 && allocated_bytes + 4096 < file_bytes);
    Ok(ExtentReport {
        extents: if contiguous {
            1
        } else {
            u32::try_from(logical.len()).unwrap_or(u32::MAX).max(1)
        },
        contiguous: contiguous && !sparse,
        sparse,
        file_bytes,
        allocated_bytes,
    })
}

#[cfg(target_os = "linux")]
fn fiemap_ioctl() -> libc::Ioctl {
    // _IOWR('f', 11, struct fiemap) with the 32-byte header size.
    const DIR: u64 = 3;
    const TYPE: u64 = b'f' as u64;
    const NR: u64 = 11;
    const SIZE: u64 = 32;
    let value = (DIR << 30) | (SIZE << 16) | (TYPE << 8) | NR;
    value as libc::Ioctl
}

#[cfg(target_os = "macos")]
fn extent_report_macos(
    file: &File,
    file_bytes: u64,
    allocated_bytes: u64,
) -> Result<ExtentReport, Error> {
    use std::os::unix::io::AsRawFd;
    #[repr(C)]
    struct Log2Phys {
        l2p_flags: u32,
        l2p_contigbytes: i64,
        l2p_devoffset: i64,
    }
    if file_bytes == 0 {
        return Ok(summarize_extents(&[], 0, allocated_bytes));
    }
    let fd = file.as_raw_fd();
    let mut offset = 0i64;
    let mut count = 0u32;
    while (offset as u64) < file_bytes && count < 4096 {
        let mut query = Log2Phys {
            l2p_flags: 0,
            l2p_contigbytes: (file_bytes as i64) - offset,
            l2p_devoffset: offset,
        };
        // SAFETY: `query` matches the macOS log2phys layout for F_LOG2PHYS_EXT.
        let rc = unsafe { libc::fcntl(fd, libc::F_LOG2PHYS_EXT, &mut query) };
        if rc == -1 {
            return Err(Error::unsupported(format!(
                "Fragment query is not available on this volume ({}).",
                std::io::Error::last_os_error()
            )));
        }
        if query.l2p_contigbytes <= 0 {
            break;
        }
        count += 1;
        offset = offset.saturating_add(query.l2p_contigbytes);
    }
    let contiguous = count <= 1;
    Ok(ExtentReport {
        extents: count.max(if file_bytes == 0 { 0 } else { 1 }),
        contiguous,
        sparse: file_bytes > 4096 && allocated_bytes + 4096 < file_bytes,
        file_bytes,
        allocated_bytes,
    })
}

#[cfg(windows)]
fn extent_report_windows(
    path: &Path,
    file_bytes: u64,
    _allocated_guess: u64,
) -> Result<ExtentReport, Error> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(Error::Io(std::io::Error::last_os_error()));
    }
    let parsed = unsafe { read_retrieval_pointers(handle) };
    unsafe { CloseHandle(handle) };
    let extents = parsed?;
    let allocated_bytes = file_bytes;
    Ok(summarize_extents(&extents, file_bytes, allocated_bytes))
}

#[cfg(windows)]
pub(crate) unsafe fn read_retrieval_pointers(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<Vec<RetrievedExtent>, Error> {
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_RETRIEVAL_POINTERS;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut start = 0i64;
    let mut all = Vec::new();
    let mut buffer = vec![0u8; 16 + 1024 * 16];
    loop {
        let mut returned = 0u32;
        let ok = DeviceIoControl(
            handle,
            FSCTL_GET_RETRIEVAL_POINTERS,
            &start as *const i64 as *const _,
            8,
            buffer.as_mut_ptr() as *mut _,
            buffer.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        );
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            // ERROR_HANDLE_EOF: the file has no allocated clusters.
            if err.raw_os_error() == Some(38) {
                break;
            }
            // ERROR_MORE_DATA still fills the buffer.
            if err.raw_os_error() != Some(234) {
                return Err(Error::unsupported(format!(
                    "Fragment query failed ({err})."
                )));
            }
        }
        let batch = parse_retrieval_pointers(&buffer[..returned as usize])?;
        if batch.is_empty() {
            break;
        }
        start = batch.last().map(|extent| extent.next_vcn).unwrap_or(start);
        let more = ok == 0;
        all.extend(batch);
        if !more {
            break;
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retrieval_pointers_round_trip_a_two_extent_buffer() {
        let mut buf = vec![0u8; 16 + 32];
        buf[0..4].copy_from_slice(&2u32.to_le_bytes());
        buf[8..16].copy_from_slice(&0i64.to_le_bytes());
        buf[16..24].copy_from_slice(&10i64.to_le_bytes());
        buf[24..32].copy_from_slice(&100i64.to_le_bytes());
        buf[32..40].copy_from_slice(&20i64.to_le_bytes());
        buf[40..48].copy_from_slice(&(-1i64).to_le_bytes());
        let extents = parse_retrieval_pointers(&buf).unwrap();
        assert_eq!(extents.len(), 2);
        assert_eq!(extents[0].lcn, 100);
        assert_eq!(extents[1].lcn, -1);
        assert_eq!(extents[1].start_vcn, 10);
        let report = summarize_extents(&extents, 20 * 4096, 10 * 4096);
        assert!(report.sparse);
        assert!(!report.contiguous);
    }

    #[test]
    fn adjacent_retrieval_runs_count_as_one_extent() {
        let split = [
            RetrievedExtent {
                start_vcn: 0,
                next_vcn: 4,
                lcn: 10,
            },
            RetrievedExtent {
                start_vcn: 4,
                next_vcn: 8,
                lcn: 14,
            },
        ];
        assert!(single_allocated_extent(&split));
        let gap = [
            RetrievedExtent {
                start_vcn: 0,
                next_vcn: 4,
                lcn: 10,
            },
            RetrievedExtent {
                start_vcn: 4,
                next_vcn: 8,
                lcn: 20,
            },
        ];
        assert!(!single_allocated_extent(&gap));
        let hole = [RetrievedExtent {
            start_vcn: 0,
            next_vcn: 4,
            lcn: -1,
        }];
        assert!(!single_allocated_extent(&hole));
    }

    #[test]
    fn one_extent_is_contiguous() {
        let extents = [RetrievedExtent {
            start_vcn: 0,
            next_vcn: 8,
            lcn: 40,
        }];
        let report = summarize_extents(&extents, 8 * 4096, 8 * 4096);
        assert!(report.contiguous);
        assert_eq!(report.summary(), "Contiguous (1 extent) ✓");
    }

    #[test]
    fn free_run_search_spans_bytes_and_rejects_a_short_gap() {
        // Bits 0-3 allocated (0x0F), then 10 free bits.
        let mut cursor = FreeRunCursor::new(8);
        assert!(cursor.push_bits(&[0x0F], 4).is_none());
        let start = cursor.push_bits(&[0x00, 0x00], 16).unwrap();
        assert_eq!(start, 4);

        let mut tight = FreeRunCursor::new(4);
        assert!(tight.push_bits(&[0x00, 0xFF], 8).is_some());
        let mut none = FreeRunCursor::new(4);
        assert!(none.push_bits(&[0xFF, 0xFF], 16).is_none());
    }
}
