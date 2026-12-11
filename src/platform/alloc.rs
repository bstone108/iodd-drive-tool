use crate::core::error::Error;
use crate::core::progress::Progress;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Move `from` onto `to`, replacing an existing file.
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

pub fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            if parent.as_os_str().is_empty() {
                return Ok(());
            }
            let dir = File::open(parent)?;
            dir.sync_all()?;
        }
    }
    let _ = path;
    Ok(())
}

/// Preallocate `size` bytes, run `write`, fsync, then publish the temp file
/// under `file_name`. The temp file is removed if `write` fails or the worker
/// is cancelled.
pub fn write_preallocated<F, P>(
    directory: &Path,
    file_name: &str,
    size: u64,
    overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut P,
    write: F,
) -> Result<PathBuf, Error>
where
    F: FnOnce(&mut File, &mut P) -> Result<(), Error>,
    P: FnMut(Progress) + ?Sized,
{
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let destination = directory.join(file_name);
    if destination.exists() && !overwrite {
        return Err(Error::AlreadyExists(destination));
    }
    let temp_path = directory.join(format!("{file_name}.partial"));
    let mut guard = TempGuard {
        path: temp_path.clone(),
        armed: true,
    };
    let mut file = File::create(&temp_path)?;
    progress(Progress::new(0, size, "Allocating"));
    preallocate(&file, size)?;
    file.seek(SeekFrom::Start(0))?;
    write(&mut file, progress)?;
    progress(Progress::new(size, size, "Syncing"));
    file.sync_all()?;
    drop(file);
    replace_file(&temp_path, &destination)?;
    guard.armed = false;
    let _ = sync_parent(&destination);
    Ok(destination)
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

pub(crate) fn preallocate(file: &File, size: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        preallocate_linux(file, size)
    }
    #[cfg(target_os = "macos")]
    {
        preallocate_macos(file, size)
    }
    #[cfg(windows)]
    {
        preallocate_windows(file, size)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        file.set_len(size)
    }
}

#[cfg(target_os = "linux")]
fn preallocate_linux(file: &File, size: u64) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // mode 0 allocates blocks and updates the file size. A failure falls
    // through to a normal set_len; the following zero write still fills
    // every byte so the result is not left sparse on purpose.
    let rc = unsafe { libc::fallocate(fd, 0, 0, size as libc::off_t) };
    if rc != 0 {
        file.set_len(size)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn preallocate_macos(file: &File, size: u64) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: size as libc::off_t,
        fst_bytesalloc: 0,
    };
    // SAFETY: `store` is a valid fstore_t and `fd` is an open file.
    let rc = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
    if rc == -1 {
        store.fst_flags = libc::F_ALLOCATEALL;
        let retry = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
        if retry == -1 {
            file.set_len(size)?;
            return Ok(());
        }
    }
    file.set_len(size)?;
    Ok(())
}

#[cfg(windows)]
fn preallocate_windows(file: &File, size: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAllocationInfo, SetEndOfFile, SetFileInformationByHandle, SetFilePointerEx,
        FILE_ALLOCATION_INFO, FILE_BEGIN,
    };
    let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: size as i64,
    };
    // SAFETY: `handle` is the open file and `info` matches FileAllocationInfo.
    let set = unsafe {
        SetFileInformationByHandle(
            handle,
            FileAllocationInfo,
            &info as *const FILE_ALLOCATION_INFO as *const _,
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    };
    if set == 0 {
        // The allocation class is a hint. Extending the file still reserves
        // the logical size, and the zero write fills it.
        let _ = set;
    }
    let moved = unsafe { SetFilePointerEx(handle, size as i64, std::ptr::null_mut(), FILE_BEGIN) };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    let ended = unsafe { SetEndOfFile(handle) };
    if ended == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn windows_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from_wide: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_wide: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
