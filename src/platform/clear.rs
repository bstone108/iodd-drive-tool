//! Clear a contiguous free run before an image is created or converted.
//!
//! Windows reads `FSCTL_GET_VOLUME_BITMAP`, plans relocations with
//! [`crate::core::planner`], and applies them with `FSCTL_MOVE_FILE`.
//! Linux and macOS cannot see or move another file's extents, so they report
//! that limitation and leave the write to the OS preallocator.
//!
//! A conversion passes its source path as pinned. That file is never relocated,
//! even when it is the only image blocking a free run.

use crate::core::error::Error;
#[cfg(windows)]
use crate::core::planner::{
    check_placement, is_image_file_name, pin_source_files, plan_contiguous_space, plan_defragment,
    ClearPlan, ClusterBitmap, FileExtent, PlannedMove, VolumeFile,
};
use crate::core::progress::Progress;
#[cfg(windows)]
use crate::platform::fragments::ExtentReport;
#[cfg(windows)]
use crate::platform::volume::{drive_letter, elevation, Elevation};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::Ordering;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClearStatus {
    Ready {
        target_lcn: u64,
        moves: u32,
    },
    UnableToClear {
        largest_free_clusters: u64,
        needed_clusters: u64,
        reason: String,
    },
    NeedsElevation {
        reason: String,
    },
}

/// Which sentence to use when a clear cannot run or the user can continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClearWording {
    Create,
    Convert,
}

impl ClearWording {
    fn when(self) -> &'static str {
        match self {
            Self::Create => "when creating",
            Self::Convert => "when converting",
        }
    }

    #[cfg(not(windows))]
    fn unsupported(self) -> String {
        format!(
            "Pre-clearing volume free space is only available on Windows volumes. OS contiguous preallocation will still be attempted {}.",
            self.when()
        )
    }

    #[cfg(windows)]
    fn anyway(self) -> &'static str {
        match self {
            Self::Create => "create the image anyway",
            Self::Convert => "convert anyway",
        }
    }

    #[cfg(windows)]
    fn no_drive_letter(self) -> String {
        format!(
            "Contiguous space can only be cleared on a drive letter. OS contiguous preallocation will still be attempted {}.",
            self.when()
        )
    }

    #[cfg(windows)]
    fn needs_elevation(self) -> String {
        format!(
            "Writing a relocation plan needs an elevated iODD Drive Tool. Restart as Administrator, or {}. OS contiguous preallocation will still be attempted {}.",
            self.anyway(),
            self.when()
        )
    }

    #[cfg(windows)]
    fn cancelled(self) -> &'static str {
        match self {
            Self::Create => "Cancelled while clearing contiguous space. Files already moved were left in place, and the image was not created.",
            Self::Convert => "Cancelled while clearing contiguous space. Files already moved were left in place, and the image was not converted.",
        }
    }
}

struct ClearJob<'a> {
    directory: &'a Path,
    needed_bytes: u64,
    pinned: Option<&'a Path>,
    wording: ClearWording,
}

pub fn clear_contiguous_space<F>(
    directory: &Path,
    needed_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ClearStatus, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    clear_job(
        &ClearJob {
            directory,
            needed_bytes,
            pinned: None,
            wording: ClearWording::Create,
        },
        cancel,
        progress,
    )
}

/// Clear space for a converted image. `source` is pinned when it is on the
/// destination volume, so the file being read is never relocated.
pub fn clear_for_conversion<F>(
    directory: &Path,
    needed_bytes: u64,
    source: &Path,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ClearStatus, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    clear_job(
        &ClearJob {
            directory,
            needed_bytes,
            pinned: Some(source),
            wording: ClearWording::Convert,
        },
        cancel,
        progress,
    )
}

fn clear_job<F>(
    job: &ClearJob<'_>,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ClearStatus, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    #[cfg(windows)]
    {
        clear_windows(job, cancel, progress)
    }
    #[cfg(not(windows))]
    {
        let _ = (
            job.directory,
            job.needed_bytes,
            job.pinned,
            cancel,
            progress,
        );
        Ok(ClearStatus::UnableToClear {
            largest_free_clusters: 0,
            needed_clusters: 0,
            reason: job.wording.unsupported(),
        })
    }
}

/// Defragment one file without splitting any other image. `Ok(None)` means the
/// planner could not prove a safe layout, and the caller may fall back to a
/// verified copy that does not move other files.
#[cfg(windows)]
pub fn defrag_preserving_images<F>(
    path: &Path,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<Option<(ExtentReport, String)>, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    defrag_windows(path, None, cancel, progress)
}

/// Same as [`defrag_preserving_images`], but `pinned` is never relocated.
/// A conversion passes the source image so post-write defrag cannot move it.
#[cfg(windows)]
pub fn defrag_preserving_images_keeping<F>(
    path: &Path,
    pinned: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<Option<(ExtentReport, String)>, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    defrag_windows(path, pinned, cancel, progress)
}

#[cfg(windows)]
fn clear_windows<F>(
    job: &ClearJob<'_>,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<ClearStatus, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    let needed_bytes = job.needed_bytes;
    if needed_bytes == 0 {
        return Ok(ClearStatus::Ready {
            target_lcn: 0,
            moves: 0,
        });
    }
    let Some(letter) = drive_letter(job.directory) else {
        return Ok(unable(0, 0, job.wording.no_drive_letter()));
    };
    progress(Progress::new(0, needed_bytes, "Reading volume layout"));
    let cluster_size = match cluster_size(letter) {
        Ok(size) if size > 0 => size,
        Ok(_) => return Ok(unable(0, 0, "The volume cluster size could not be read.")),
        Err(status) => return Ok(status),
    };
    let needed_clusters = needed_bytes.div_ceil(cluster_size);
    let volume = match open_volume(letter, true) {
        Opened::Handle(handle) => handle,
        Opened::ReadOnly(handle) => {
            let bitmap = match read_bitmap(handle.raw()) {
                Ok(bitmap) => bitmap,
                Err(Error::NeedsElevation(reason)) => {
                    return Ok(ClearStatus::NeedsElevation { reason })
                }
                Err(err) => return Ok(unable(0, needed_clusters, err.to_string())),
            };
            if let Some(target_lcn) = bitmap.first_free_run(needed_clusters) {
                return Ok(ClearStatus::Ready {
                    target_lcn,
                    moves: 0,
                });
            }
            return Ok(elevation_or_unable(
                &job.wording.needs_elevation(),
                bitmap.largest_free_run(),
                needed_clusters,
            ));
        }
        Opened::Status(status) => return Ok(status),
    };
    let bitmap = match read_bitmap(volume.raw()) {
        Ok(bitmap) => bitmap,
        Err(Error::NeedsElevation(reason)) => return Ok(ClearStatus::NeedsElevation { reason }),
        Err(err) => return Ok(unable(0, needed_clusters, err.to_string())),
    };
    if let Some(target_lcn) = bitmap.first_free_run(needed_clusters) {
        return Ok(ClearStatus::Ready {
            target_lcn,
            moves: 0,
        });
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let mut listed = collect_files(letter, cancel, progress)?;
    let pinned_ids = pin_listed(&mut listed, job.pinned);
    let files: Vec<VolumeFile> = listed.iter().map(|item| item.file.clone()).collect();
    let plan = plan_contiguous_space(&bitmap, cluster_size, needed_clusters, &files);
    let ClearPlan::Ready { target_lcn, moves } = plan else {
        return Ok(plan_status(plan));
    };
    if moves.is_empty() {
        return Ok(ClearStatus::Ready {
            target_lcn,
            moves: 0,
        });
    }
    if moves_touch(&moves, &pinned_ids) {
        return Ok(unable(
            bitmap.largest_free_run(),
            needed_clusters,
            "The relocation plan would move the source image, so no files were moved.",
        ));
    }
    if !plan_is_safe(&bitmap, &files, &moves, needed_clusters, None) {
        return Ok(unable(
            bitmap.largest_free_run(),
            needed_clusters,
            "The relocation plan could not prove every image stays in one fragment, so no files were moved.",
        ));
    }
    if let Err(err) = execute_moves(
        &volume,
        &listed,
        &moves,
        cluster_size,
        cancel,
        progress,
        job.wording.cancelled(),
    ) {
        if matches!(err, Error::Cancelled) || err.to_string().contains("Cancelled while clearing") {
            return Err(err);
        }
        return Ok(unable(
            bitmap.largest_free_run(),
            needed_clusters,
            err.to_string(),
        ));
    }
    verify_clear(&volume, &listed, &moves, needed_clusters, None)
}

#[cfg(windows)]
fn defrag_windows<F>(
    path: &Path,
    pinned: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<Option<(ExtentReport, String)>, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    let Some(letter) = drive_letter(path) else {
        return Ok(None);
    };
    progress(Progress::new(0, 1, "Reading volume layout"));
    let cluster_size = match cluster_size(letter) {
        Ok(size) if size > 0 => size,
        _ => return Ok(None),
    };
    let Opened::Handle(volume) = open_volume(letter, true) else {
        return Ok(None);
    };
    let bitmap = match read_bitmap(volume.raw()) {
        Ok(bitmap) => bitmap,
        Err(_) => return Ok(None),
    };
    let mut listed = collect_files(letter, cancel, progress)?;
    ensure_target(&mut listed, path)?;
    let pinned_ids = pin_listed(&mut listed, pinned.filter(|kept| !same_file(kept, path)));
    let Some(target) = listed.iter().find(|item| same_file(&item.path, path)) else {
        return Ok(None);
    };
    let target_id = target.file.id;
    let files: Vec<VolumeFile> = listed.iter().map(|item| item.file.clone()).collect();
    let plan = plan_defragment(&bitmap, cluster_size, &files, target_id);
    let ClearPlan::Ready { moves, .. } = plan else {
        return Ok(None);
    };
    if moves_touch(&moves, &pinned_ids) {
        return Ok(None);
    }
    let needed = files
        .iter()
        .find(|file| file.id == target_id)
        .map(VolumeFile::cluster_count)
        .unwrap_or(0);
    if !plan_is_safe(&bitmap, &files, &moves, needed, Some(target_id)) {
        return Ok(None);
    }
    if moves.is_empty() {
        let report = crate::platform::fragments::extent_report(path)?;
        return Ok(Some((report, "Already contiguous".to_string())));
    }
    execute_moves(
        &volume,
        &listed,
        &moves,
        cluster_size,
        cancel,
        progress,
        "Cancelled while clearing contiguous space. Files already moved were left in place.",
    )?;
    let status = verify_clear(&volume, &listed, &moves, needed, Some(target_id))?;
    if !matches!(status, ClearStatus::Ready { .. }) {
        return Ok(None);
    }
    let report = crate::platform::fragments::extent_report(path)?;
    let method = if moves.iter().any(|step| step.file_id != target_id) {
        "Cleared contiguous space without splitting other images"
    } else {
        "Moved into a contiguous free run"
    };
    Ok(Some((report, method.to_string())))
}

#[cfg(windows)]
fn plan_is_safe(
    bitmap: &ClusterBitmap,
    files: &[VolumeFile],
    moves: &[PlannedMove],
    needed: u64,
    anchor: Option<u64>,
) -> bool {
    let Ok(check) = check_placement(bitmap, files, moves, needed) else {
        return false;
    };
    let moved: std::collections::BTreeSet<u64> = moves.iter().map(|step| step.file_id).collect();
    let images_ok = files.iter().filter(|file| file.is_image).all(|file| {
        let Some(landed) = check.files.iter().find(|item| item.id == file.id) else {
            return false;
        };
        if moved.contains(&file.id) {
            landed.fragments == 1
        } else {
            true
        }
    });
    if !images_ok {
        return false;
    }
    if let Some(anchor) = anchor {
        check
            .files
            .iter()
            .find(|file| file.id == anchor)
            .is_some_and(|file| file.fragments == 1)
    } else {
        check.first_adequate_lcn.is_some()
    }
}

#[cfg(windows)]
fn plan_status(plan: ClearPlan) -> ClearStatus {
    match plan {
        ClearPlan::Ready { target_lcn, moves } => ClearStatus::Ready {
            target_lcn,
            moves: u32::try_from(moves.len()).unwrap_or(u32::MAX),
        },
        ClearPlan::UnableToClear {
            largest_free_clusters,
            needed_clusters,
            reason,
        } => ClearStatus::UnableToClear {
            largest_free_clusters,
            needed_clusters,
            reason,
        },
    }
}

#[cfg(windows)]
fn unable(largest: u64, needed: u64, reason: impl Into<String>) -> ClearStatus {
    ClearStatus::UnableToClear {
        largest_free_clusters: largest,
        needed_clusters: needed,
        reason: reason.into(),
    }
}

#[cfg(windows)]
fn elevation_or_unable(reason: &str, largest: u64, needed: u64) -> ClearStatus {
    if elevation() == Elevation::NotElevated {
        ClearStatus::NeedsElevation {
            reason: reason.to_string(),
        }
    } else {
        unable(largest, needed, reason)
    }
}

#[cfg(windows)]
struct ListedFile {
    path: PathBuf,
    file: VolumeFile,
}

#[cfg(windows)]
struct VolumeHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl VolumeHandle {
    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }
}

#[cfg(windows)]
impl Drop for VolumeHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
enum Opened {
    Handle(VolumeHandle),
    ReadOnly(VolumeHandle),
    Status(ClearStatus),
}

#[cfg(windows)]
fn open_volume(letter: char, write: bool) -> Opened {
    use std::io;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let volume = format!("\\\\.\\{letter}:");
    let wide: Vec<u16> = volume.encode_utf16().chain(Some(0)).collect();
    let access = if write {
        FILE_GENERIC_READ | FILE_GENERIC_WRITE
    } else {
        FILE_GENERIC_READ
    };
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle != INVALID_HANDLE_VALUE {
        return if write {
            Opened::Handle(VolumeHandle(handle))
        } else {
            Opened::ReadOnly(VolumeHandle(handle))
        };
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(5) {
        if write {
            return match open_volume(letter, false) {
                Opened::Handle(handle) | Opened::ReadOnly(handle) => Opened::ReadOnly(handle),
                other => other,
            };
        }
        return Opened::Status(elevation_or_unable(
            "Reading the volume bitmap to clear contiguous space needs an elevated iODD Drive Tool. Restart as Administrator, or create the image anyway. OS contiguous preallocation will still be attempted when creating.",
            0,
            0,
        ));
    }
    Opened::Status(unable(
        0,
        0,
        format!("The volume could not be opened ({err})."),
    ))
}

#[cfg(windows)]
fn cluster_size(letter: char) -> Result<u64, ClearStatus> {
    use std::io;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceW;
    let root = format!("{letter}:\\");
    let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
    let mut sectors = 0u32;
    let mut bytes = 0u32;
    let mut free_clusters = 0u32;
    let mut total = 0u32;
    let ok = unsafe {
        GetDiskFreeSpaceW(
            wide.as_ptr(),
            &mut sectors,
            &mut bytes,
            &mut free_clusters,
            &mut total,
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(5) {
            return Err(elevation_or_unable(
                "Reading the volume cluster size needs an elevated iODD Drive Tool. Restart as Administrator, or create the image anyway. OS contiguous preallocation will still be attempted when creating.",
                0,
                0,
            ));
        }
        return Err(unable(
            0,
            0,
            format!("The volume cluster size could not be read ({err})."),
        ));
    }
    Ok(u64::from(sectors).saturating_mul(u64::from(bytes)))
}

#[cfg(windows)]
fn read_bitmap(handle: windows_sys::Win32::Foundation::HANDLE) -> Result<ClusterBitmap, Error> {
    use std::io;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_VOLUME_BITMAP;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut start_lcn = 0i64;
    let mut raw = Vec::new();
    let mut bits_read = 0u64;
    let mut total_clusters = None;
    let mut buffer = vec![0u8; 1024 * 1024];
    for _ in 0..8192 {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_VOLUME_BITMAP,
                &start_lcn as *const i64 as *const _,
                8,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if returned < 16 {
            if raw.is_empty() {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(5) {
                    return Err(Error::NeedsElevation(
                        "Reading the volume bitmap to clear contiguous space needs an elevated iODD Drive Tool.".to_string(),
                    ));
                }
                return Err(Error::Io(err));
            }
            break;
        }
        let starting = i64::from_le_bytes(buffer[0..8].try_into().unwrap_or([0; 8]));
        let size = i64::from_le_bytes(buffer[8..16].try_into().unwrap_or([0; 8]));
        if total_clusters.is_none() {
            total_clusters = u64::try_from(size.max(0)).ok();
        }
        let available = (returned as usize)
            .saturating_sub(16)
            .min(buffer.len() - 16);
        let valid = ((available as u64) * 8).min(u64::try_from(size.max(0)).unwrap_or(0));
        let copy_bytes = valid.div_ceil(8) as usize;
        raw.extend_from_slice(&buffer[16..16 + copy_bytes.min(available)]);
        bits_read += valid;
        start_lcn = starting.saturating_add(i64::try_from(valid).unwrap_or(i64::MAX));
        if ok != 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(234) {
            break;
        }
        if total_clusters.is_some_and(|total| bits_read >= total) {
            break;
        }
    }
    let count = total_clusters.unwrap_or(bits_read).max(bits_read);
    let mut bitmap = ClusterBitmap::from_allocated_bits(count, &raw);
    if bits_read < count {
        bitmap.set_used(bits_read, count - bits_read);
    }
    Ok(bitmap)
}

#[cfg(windows)]
fn collect_files<F>(
    letter: char,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<Vec<ListedFile>, Error>
where
    F: FnMut(Progress) + ?Sized,
{
    use std::fs;
    let root = PathBuf::from(format!("{letter}:\\"));
    let mut listed = Vec::new();
    let mut stack = vec![root];
    let mut seen = std::collections::BTreeSet::new();
    let mut next_id = 1u64;
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let key = dir.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || is_reparse_point(&path) {
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if let Some(file) = describe_file(&path, next_id) {
                next_id += 1;
                listed.push(ListedFile { path, file });
            }
            if listed.len().is_multiple_of(64) {
                progress(Progress::new(0, 1, "Reading volume layout"));
            }
        }
    }
    Ok(listed)
}

#[cfg(windows)]
fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    std::fs::symlink_metadata(path)
        .ok()
        .is_some_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(windows)]
fn describe_file(path: &Path, id: u64) -> Option<VolumeFile> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SYSTEM;
    let name = path
        .file_name()
        .map(|part| part.to_string_lossy().into_owned())
        .unwrap_or_default();
    let meta = std::fs::metadata(path).ok()?;
    let system = meta.file_attributes() & FILE_ATTRIBUTE_SYSTEM != 0 || name.starts_with('$');
    let (extents, sparse) = match read_extents(path) {
        Ok(extents) => extents,
        Err(_) => return None,
    };
    if extents.is_empty() && !sparse {
        return None;
    }
    Some(VolumeFile {
        id,
        name,
        extents,
        movable: !system && !sparse,
        is_image: is_image_file_name(path.to_string_lossy().as_ref()),
    })
}

#[cfg(windows)]
fn read_extents(path: &Path) -> Result<(Vec<FileExtent>, bool), Error> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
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
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::Io(std::io::Error::last_os_error()));
    }
    let parsed = unsafe { crate::platform::fragments::read_retrieval_pointers(handle) };
    unsafe { CloseHandle(handle) };
    let retrieved = parsed?;
    let sparse = retrieved.iter().any(|extent| extent.lcn < 0);
    let mut extents = Vec::new();
    for extent in retrieved {
        if extent.lcn < 0 || extent.next_vcn <= extent.start_vcn {
            continue;
        }
        let Ok(lcn) = u64::try_from(extent.lcn) else {
            continue;
        };
        let Ok(vcn) = u64::try_from(extent.start_vcn) else {
            continue;
        };
        extents.push(FileExtent {
            vcn,
            lcn,
            clusters: u64::try_from(extent.next_vcn - extent.start_vcn).unwrap_or(0),
        });
    }
    Ok((extents, sparse))
}

#[cfg(windows)]
fn pin_listed(listed: &mut [ListedFile], pinned: Option<&Path>) -> Vec<u64> {
    let Some(pinned) = pinned else {
        return Vec::new();
    };
    let ids: Vec<u64> = listed
        .iter()
        .filter(|item| same_file(&item.path, pinned))
        .map(|item| item.file.id)
        .collect();
    if ids.is_empty() {
        return ids;
    }
    let mut snapshot: Vec<VolumeFile> = listed.iter().map(|item| item.file.clone()).collect();
    pin_source_files(&mut snapshot, &ids);
    for (item, file) in listed.iter_mut().zip(snapshot) {
        item.file.movable = file.movable;
    }
    ids
}

#[cfg(windows)]
fn moves_touch(moves: &[PlannedMove], pinned_ids: &[u64]) -> bool {
    moves.iter().any(|step| pinned_ids.contains(&step.file_id))
}

#[cfg(windows)]
fn ensure_target(listed: &mut Vec<ListedFile>, path: &Path) -> Result<(), Error> {
    if listed.iter().any(|item| same_file(&item.path, path)) {
        return Ok(());
    }
    let id = listed.iter().map(|item| item.file.id).max().unwrap_or(0) + 1;
    if let Some(file) = describe_file(path, id) {
        listed.push(ListedFile {
            path: path.to_path_buf(),
            file,
        });
    }
    Ok(())
}

#[cfg(windows)]
fn same_file(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

#[cfg(windows)]
fn execute_moves<F>(
    volume: &VolumeHandle,
    listed: &[ListedFile],
    moves: &[PlannedMove],
    cluster_size: u64,
    cancel: &AtomicBool,
    progress: &mut F,
    cancelled: &str,
) -> Result<(), Error>
where
    F: FnMut(Progress) + ?Sized,
{
    let mut handles = Vec::new();
    for step in moves {
        if handles.iter().any(|(id, _)| *id == step.file_id) {
            continue;
        }
        let Some(item) = listed.iter().find(|item| item.file.id == step.file_id) else {
            return Err(Error::invalid(
                "A planned file was not on the volume. No files were moved.",
            ));
        };
        let handle = match open_for_move(&item.path) {
            Ok(handle) => handle,
            Err(err) => {
                return Err(Error::invalid(format!(
                    "Could not open {} to relocate it ({err}). No files were moved.",
                    item.path.display()
                )));
            }
        };
        handles.push((step.file_id, handle));
    }
    let total = moves
        .iter()
        .map(|step| step.cluster_count.saturating_mul(cluster_size))
        .sum::<u64>();
    let mut done = 0u64;
    for step in moves {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::invalid(cancelled));
        }
        let Some((_, handle)) = handles.iter().find(|(id, _)| *id == step.file_id) else {
            return Err(Error::invalid(
                "A planned file handle was missing. No further files were moved.",
            ));
        };
        if let Err(err) = move_range(volume.raw(), handle.raw(), step) {
            let name = listed
                .iter()
                .find(|item| item.file.id == step.file_id)
                .map(|item| item.path.display().to_string())
                .unwrap_or_else(|| format!("file {}", step.file_id));
            return Err(Error::invalid(format!(
                "Windows could not move {name} ({err}). No further files were moved."
            )));
        }
        done = done.saturating_add(step.cluster_count.saturating_mul(cluster_size));
        progress(Progress::new(done, total, "Clearing contiguous space"));
    }
    Ok(())
}

#[cfg(windows)]
fn open_for_move(path: &Path) -> Result<VolumeHandle, std::io::Error> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(VolumeHandle(handle))
    }
}

#[cfg(windows)]
fn move_range(
    volume: windows_sys::Win32::Foundation::HANDLE,
    file: windows_sys::Win32::Foundation::HANDLE,
    step: &PlannedMove,
) -> Result<(), std::io::Error> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Ioctl::FSCTL_MOVE_FILE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    #[repr(C)]
    struct MoveFileData {
        file_handle: HANDLE,
        starting_vcn: i64,
        starting_lcn: i64,
        cluster_count: u32,
    }
    let mut remaining = step.cluster_count;
    let mut vcn =
        i64::try_from(step.starting_vcn).map_err(|_| std::io::Error::other("VCN overflow"))?;
    let mut lcn =
        i64::try_from(step.dest_lcn).map_err(|_| std::io::Error::other("LCN overflow"))?;
    while remaining > 0 {
        let chunk = u32::try_from(remaining.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
        let data = MoveFileData {
            file_handle: file,
            starting_vcn: vcn,
            starting_lcn: lcn,
            cluster_count: chunk,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                volume,
                FSCTL_MOVE_FILE,
                &data as *const MoveFileData as *const _,
                std::mem::size_of::<MoveFileData>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let chunk = u64::from(chunk);
        remaining -= chunk;
        vcn += i64::try_from(chunk).unwrap_or(0);
        lcn += i64::try_from(chunk).unwrap_or(0);
    }
    Ok(())
}

#[cfg(windows)]
fn verify_clear(
    volume: &VolumeHandle,
    listed: &[ListedFile],
    moves: &[PlannedMove],
    needed_clusters: u64,
    anchor: Option<u64>,
) -> Result<ClearStatus, Error> {
    use crate::platform::fragments::single_allocated_extent;
    let bitmap = read_bitmap(volume.raw())?;
    if anchor.is_none() && bitmap.first_free_run(needed_clusters).is_none() {
        return Ok(unable(
            bitmap.largest_free_run(),
            needed_clusters,
            format!(
                "Files were moved, but the volume still has no contiguous run of {needed_clusters} clusters. Largest contiguous free run is {} clusters.",
                bitmap.largest_free_run()
            ),
        ));
    }
    let mut checked = std::collections::BTreeSet::new();
    for step in moves {
        if !checked.insert(step.file_id) {
            continue;
        }
        let Some(item) = listed.iter().find(|item| item.file.id == step.file_id) else {
            continue;
        };
        let must_be_one = item.file.is_image || anchor == Some(step.file_id);
        if !must_be_one {
            continue;
        }
        let (extents, sparse) = read_extents(&item.path)?;
        let retrieved = extents_as_retrieved(&extents, sparse);
        if sparse || !single_allocated_extent(&retrieved) {
            let count = retrieved.iter().filter(|extent| extent.lcn >= 0).count();
            return Ok(unable(
                bitmap.largest_free_run(),
                needed_clusters,
                format!(
                    "{} was left in {count} fragments after moving. The clear was not accepted.",
                    item.file.name
                ),
            ));
        }
    }
    let target = bitmap.first_free_run(needed_clusters).unwrap_or(0);
    Ok(ClearStatus::Ready {
        target_lcn: target,
        moves: u32::try_from(moves.len()).unwrap_or(u32::MAX),
    })
}

#[cfg(windows)]
fn extents_as_retrieved(
    extents: &[FileExtent],
    sparse: bool,
) -> Vec<crate::platform::fragments::RetrievedExtent> {
    let mut out = Vec::new();
    if sparse {
        out.push(crate::platform::fragments::RetrievedExtent {
            start_vcn: 0,
            next_vcn: 1,
            lcn: -1,
        });
    }
    for extent in extents {
        out.push(crate::platform::fragments::RetrievedExtent {
            start_vcn: i64::try_from(extent.vcn).unwrap_or(i64::MAX),
            next_vcn: i64::try_from(extent.vcn.saturating_add(extent.clusters)).unwrap_or(i64::MAX),
            lcn: i64::try_from(extent.lcn).unwrap_or(i64::MAX),
        });
    }
    out
}
