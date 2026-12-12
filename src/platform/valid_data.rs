//! Windows fast allocation via `SetFileValidData`.
//!
//! NTFS normally zeroes a new file as it extends it. An elevated process can
//! enable `SeManageVolumePrivilege` and mark the allocated range valid without
//! that zeroing pass. The caller still has to overwrite the head and tail of
//! the virtual disk so a stale MBR or backup GPT cannot survive.

use std::fs::File;
use std::io;

pub fn try_set_valid_data(file: &File, length: u64) -> io::Result<()> {
    #[cfg(windows)]
    {
        enable_manage_volume()?;
        set_valid_data(file, length)
    }
    #[cfg(not(windows))]
    {
        let _ = (file, length);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SetFileValidData is only available on Windows.",
        ))
    }
}

#[cfg(windows)]
fn enable_manage_volume() -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, SetLastError};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;

    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let name: Vec<u16> = "SeManageVolumePrivilege"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut luid = windows_sys::Win32::Foundation::LUID {
            LowPart: 0,
            HighPart: 0,
        };
        if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) == 0 {
            let err = io::Error::last_os_error();
            let _ = CloseHandle(token);
            return Err(err);
        }
        let mut privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        SetLastError(0);
        let adjusted = AdjustTokenPrivileges(
            token,
            0,
            &mut privileges,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let code = GetLastError();
        let _ = CloseHandle(token);
        if adjusted == 0 || code == ERROR_NOT_ALL_ASSIGNED {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn set_valid_data(file: &File, length: u64) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileValidData;
    let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    // SAFETY: `handle` is the open file. `length` is its logical size, which
    // `SetEndOfFile` already established during preallocation.
    let ok = unsafe { SetFileValidData(handle, length as i64) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
