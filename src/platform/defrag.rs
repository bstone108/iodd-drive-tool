//! Make one file contiguous without discarding its bytes.
//!
//! Windows plans relocations that leave every moved image in one extent, then
//! applies them with `FSCTL_MOVE_FILE`. It never runs `defrag.exe /X`, because
//! that can split another image to buy a free run. Linux and macOS use a
//! verified copy: preallocate, copy, fsync, compare, and only then replace the
//! original. That copy does not move any other file.

use crate::core::copy::{copy_bytes, files_identical};
use crate::core::error::Error;
use crate::core::progress::Progress;
use crate::platform::alloc::{preallocate, replace_file, sync_parent};
#[cfg(windows)]
use crate::platform::clear::{defrag_preserving_images, defrag_preserving_images_keeping};
use crate::platform::fragments::{extent_report, ExtentReport};
#[cfg(windows)]
use crate::platform::fragments::{FreeRunCursor, RetrievedExtent};
#[cfg(windows)]
use crate::platform::volume::drive_letter;
use crate::platform::volume::{elevation, volume_facts, Elevation};
use std::fs::{self, File};
#[cfg(windows)]
use std::io;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Debug)]
pub struct DefragOutcome {
    pub fragments: ExtentReport,
    pub method: String,
}

pub fn make_contiguous<F: FnMut(Progress) + ?Sized>(
    path: &Path,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<DefragOutcome, Error> {
    let before = extent_report(path)?;
    if before.contiguous && !before.sparse {
        return Ok(DefragOutcome {
            fragments: before,
            method: "Already contiguous".to_string(),
        });
    }
    #[cfg(windows)]
    if elevation() == Elevation::Elevated {
        if let Some((fragments, method)) = defrag_preserving_images(path, cancel, progress)? {
            return Ok(DefragOutcome { fragments, method });
        }
    }
    match rewrite_contiguous(path, cancel, progress) {
        Ok(outcome) if outcome.fragments.contiguous => Ok(outcome),
        Ok(outcome) => {
            if elevation() == Elevation::NotElevated {
                return Err(Error::NeedsElevation(format!(
                    "No single contiguous free run was available, and the copy still has {} extents. Relocating other files without splitting an image needs an elevated iODD Drive Tool. Restart as Administrator, or free more space on the volume. The original bytes were only replaced when the copy verified.",
                    outcome.fragments.extents
                )));
            }
            Err(Error::unsupported(format!(
                "The filesystem did not allocate a single extent ({} remaining). The file was left as the verified copy. Online block movement is not available beyond this.",
                outcome.fragments.extents
            )))
        }
        Err(err) => Err(err),
    }
}

/// Copy to a new preallocated file, verify every byte, then replace.
pub fn rewrite_contiguous<F: FnMut(Progress) + ?Sized>(
    path: &Path,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<DefragOutcome, Error> {
    let before = extent_report(path).ok();
    let source_len = fs::metadata(path)?.len();
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let facts = volume_facts(parent, path)?;
    if source_len > facts.free_bytes {
        return Err(Error::invalid(
            "Not enough free space to rewrite the file contiguously.",
        ));
    }
    let temp_name = format!(
        ".{}.iodd-tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("image")
    );
    let temp = parent.join(temp_name);
    let mut guard = TempGuard {
        path: temp.clone(),
        armed: true,
    };
    let mut output = File::create(&temp)?;
    progress(Progress::new(0, source_len, "Allocating contiguous copy"));
    preallocate(&output, source_len)?;
    output.seek(SeekFrom::Start(0))?;
    let mut input = File::open(path)?;
    copy_bytes(
        &mut input,
        &mut output,
        source_len,
        0,
        source_len,
        "Copying",
        cancel,
        progress,
    )?;
    output.sync_all()?;
    drop(output);
    drop(input);
    if !files_identical(path, &temp)? {
        return Err(Error::invalid(
            "The contiguous copy did not match the original. The original was left unchanged.",
        ));
    }
    let copied = extent_report(&temp)?;
    if let Some(before) = &before {
        if !copied.contiguous && copied.extents >= before.extents && !before.contiguous {
            return Err(Error::unsupported(
                "This filesystem did not allocate fewer extents. The original file was left unchanged.",
            ));
        }
    }
    replace_file(&temp, path)?;
    guard.armed = false;
    let _ = sync_parent(path);
    let fragments = extent_report(path).unwrap_or(copied);
    Ok(DefragOutcome {
        fragments,
        method: "Verified contiguous copy".to_string(),
    })
}

struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
fn try_move_file(path: &Path) -> Result<Option<DefragOutcome>, Error> {
    // The move is best-effort. Any failure falls back to the verified copy.
    match move_clusters(path) {
        Ok(()) => {
            let fragments = extent_report(path)?;
            if fragments.contiguous {
                Ok(Some(DefragOutcome {
                    fragments,
                    method: "Moved into a contiguous free run".to_string(),
                }))
            } else {
                Ok(None)
            }
        }
        Err(Error::NeedsElevation(_)) => Ok(None),
        Err(_) => Ok(None),
    }
}

#[cfg(windows)]
fn move_clusters(path: &Path) -> Result<(), Error> {
    use crate::platform::fragments::parse_retrieval_pointers;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_GET_VOLUME_BITMAP, FSCTL_MOVE_FILE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    let letter = drive_letter(path).ok_or_else(|| {
        Error::unsupported("In-place defrag needs a drive letter. The copy fallback will be used.")
    })?;
    let volume = format!("\\\\.\\{letter}:");
    let volume_wide: Vec<u16> = volume.encode_utf16().chain(Some(0)).collect();
    let volume_handle = unsafe {
        CreateFileW(
            volume_wide.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if volume_handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(5) {
            return Err(Error::NeedsElevation(
                "Reading the volume bitmap needs an elevated iODD Drive Tool.".to_string(),
            ));
        }
        return Err(Error::Io(err));
    }

    let file_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let file_handle = unsafe {
        CreateFileW(
            file_wide.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if file_handle == INVALID_HANDLE_VALUE {
        unsafe { CloseHandle(volume_handle) };
        return Err(Error::Io(io::Error::last_os_error()));
    }

    let result = unsafe {
        move_with_handles(
            file_handle,
            volume_handle,
            &|handle, start, buffer| {
                let mut returned = 0u32;
                let ok = DeviceIoControl(
                    handle,
                    FSCTL_GET_RETRIEVAL_POINTERS,
                    start as *const i64 as *const _,
                    8,
                    buffer.as_mut_ptr() as *mut _,
                    buffer.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                );
                (
                    ok,
                    returned,
                    parse_retrieval_pointers(&buffer[..returned as usize]).ok(),
                )
            },
            &|handle, starting_lcn, buffer| {
                let mut returned = 0u32;
                let ok = DeviceIoControl(
                    handle,
                    FSCTL_GET_VOLUME_BITMAP,
                    starting_lcn as *const i64 as *const _,
                    8,
                    buffer.as_mut_ptr() as *mut _,
                    buffer.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                );
                (ok, returned)
            },
            &|file_handle, volume_handle, starting_vcn, starting_lcn, clusters| {
                #[repr(C)]
                struct MoveFileData {
                    file_handle: HANDLE,
                    starting_vcn: i64,
                    starting_lcn: i64,
                    cluster_count: u32,
                }
                let data = MoveFileData {
                    file_handle,
                    starting_vcn,
                    starting_lcn,
                    cluster_count: clusters,
                };
                let mut returned = 0u32;
                DeviceIoControl(
                    volume_handle,
                    FSCTL_MOVE_FILE,
                    &data as *const MoveFileData as *const _,
                    std::mem::size_of::<MoveFileData>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            },
        )
    };
    unsafe {
        CloseHandle(file_handle);
        CloseHandle(volume_handle);
    }
    result
}

#[cfg(windows)]
type FileHandle = windows_sys::Win32::Foundation::HANDLE;

#[cfg(windows)]
type RetrievalQuery =
    dyn Fn(FileHandle, &i64, &mut [u8]) -> (i32, u32, Option<Vec<RetrievedExtent>>);

#[cfg(windows)]
type BitmapQuery = dyn Fn(FileHandle, &i64, &mut [u8]) -> (i32, u32);

#[cfg(windows)]
type MoveClusters = dyn Fn(FileHandle, FileHandle, i64, i64, u32) -> i32;

#[cfg(windows)]
unsafe fn move_with_handles(
    file_handle: FileHandle,
    volume_handle: FileHandle,
    retrieval: &RetrievalQuery,
    bitmap: &BitmapQuery,
    move_file: &MoveClusters,
) -> Result<(), Error> {
    let mut buffer = vec![0u8; 16 + 1024 * 16];
    let mut start = 0i64;
    let mut extents = Vec::new();
    loop {
        let (ok, returned, parsed) = retrieval(file_handle, &start, &mut buffer);
        let batch = parsed.unwrap_or_default();
        if batch.is_empty() && ok == 0 {
            return Err(Error::unsupported(
                "The file's cluster map could not be read.",
            ));
        }
        if batch.is_empty() {
            break;
        }
        start = batch.last().map(|extent| extent.next_vcn).unwrap_or(start);
        let more = ok == 0 && returned > 0;
        extents.extend(batch);
        if !more {
            break;
        }
    }
    let need: i64 = extents
        .iter()
        .filter(|extent| extent.lcn >= 0)
        .map(|extent| extent.next_vcn - extent.start_vcn)
        .sum();
    if need <= 0 {
        return Ok(());
    }
    let mut cursor = FreeRunCursor::new(need as u64);
    let mut lcn = 0i64;
    let mut bitmap_buf = vec![0u8; 1024 * 1024];
    let mut found = None;
    for _ in 0..64 {
        let (ok, returned) = bitmap(volume_handle, &lcn, &mut bitmap_buf);
        if returned < 16 {
            break;
        }
        let starting = i64::from_le_bytes(bitmap_buf[0..8].try_into().unwrap_or([0; 8]));
        let size = i64::from_le_bytes(bitmap_buf[8..16].try_into().unwrap_or([0; 8]));
        let bytes = returned.saturating_sub(16) as usize;
        let bits = (bytes as u64) * 8;
        let valid = bits.min(size.max(0) as u64);
        if let Some(run) = cursor.push_bits(&bitmap_buf[16..16 + bytes], valid) {
            found = Some(run);
            break;
        }
        lcn = starting.saturating_add(valid as i64);
        if ok != 0 {
            break;
        }
    }
    let Some(run) = found else {
        return Err(Error::unsupported(
            "No single contiguous free run is large enough for this file.",
        ));
    };
    let mut dest = run as i64;
    for extent in &extents {
        if extent.lcn < 0 {
            continue;
        }
        let clusters = (extent.next_vcn - extent.start_vcn) as u32;
        let moved = move_file(file_handle, volume_handle, extent.start_vcn, dest, clusters);
        if moved == 0 {
            return Err(Error::unsupported(
                "Windows could not move this file's clusters. The copy fallback will be used.",
            ));
        }
        dest += i64::from(clusters);
    }
    Ok(())
}

/// After a converted image is written, try to leave it as one extent.
///
/// The new file may be slid into an existing free run. If it is still
/// fragmented, the image-preserving planner may move other files, but only
/// when every moved image finishes as one fragment. `pinned` is never moved.
/// Pass the conversion source. When `pinned` is the file just written, it is
/// the defrag target and is not treated as pinned.
pub fn consolidate_new_image(path: &Path, pinned: Option<&Path>) {
    #[cfg(windows)]
    {
        if elevation() != Elevation::Elevated {
            return;
        }
        let Ok(report) = extent_report(path) else {
            return;
        };
        if report.contiguous && !report.sparse {
            return;
        }
        if matches!(try_move_file(path), Ok(Some(_))) {
            return;
        }
        let cancel = AtomicBool::new(false);
        let _ = defrag_preserving_images_keeping(path, pinned, &cancel, &mut |_| {});
    }
    #[cfg(not(windows))]
    {
        let _ = (path, pinned);
    }
}

/// After a new image is written, move that file alone into an existing free
/// run when Windows split it. Other files are not moved.
pub fn try_move_new_file_contiguous(path: &Path) {
    #[cfg(windows)]
    {
        if elevation() != Elevation::Elevated {
            return;
        }
        let Ok(report) = extent_report(path) else {
            return;
        };
        if report.contiguous && !report.sparse {
            return;
        }
        let _ = try_move_file(path);
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}
