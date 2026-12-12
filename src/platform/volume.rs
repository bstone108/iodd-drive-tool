use crate::core::error::Error;
use crate::core::validate::VolumeFacts;
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elevation {
    Elevated,
    NotElevated,
    NotApplicable,
}

pub fn volume_facts(directory: &Path, destination: &Path) -> Result<VolumeFacts, Error> {
    if !directory.is_dir() {
        return Ok(VolumeFacts {
            exists: false,
            free_bytes: 0,
            filesystem: String::new(),
            entries: 0,
            destination_exists: destination.exists(),
            destination_is_dir: destination.is_dir(),
        });
    }
    let free_bytes = free_bytes(directory)?;
    let filesystem = filesystem_name(directory);
    let entries = fs::read_dir(directory)?
        .filter(|entry| entry.is_ok())
        .count();
    Ok(VolumeFacts {
        exists: true,
        free_bytes,
        filesystem,
        entries,
        destination_exists: destination.exists(),
        destination_is_dir: destination.is_dir(),
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn drive_letter(path: &Path) -> Option<char> {
    let text = path.to_string_lossy();
    let mut chars = text.chars();
    let letter = chars.next()?;
    if chars.next() == Some(':') && letter.is_ascii_alphabetic() {
        Some(letter.to_ascii_uppercase())
    } else {
        None
    }
}

pub fn elevation() -> Elevation {
    #[cfg(windows)]
    {
        if token_is_elevated() {
            Elevation::Elevated
        } else {
            Elevation::NotElevated
        }
    }
    #[cfg(not(windows))]
    {
        Elevation::NotApplicable
    }
}

pub fn relaunch_elevated() -> Result<(), Error> {
    relaunch_elevated_with_args(&[])
}

/// Quote arguments the way `CommandLineToArgvW` parses them.
pub fn windows_argument_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn relaunch_elevated_with_args(args: &[String]) -> Result<(), Error> {
    #[cfg(windows)]
    {
        let line = if args.is_empty() {
            None
        } else {
            Some(windows_argument_line(args))
        };
        relaunch_windows(line.as_deref())
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        Err(Error::unsupported(
            "Elevation is only available on Windows.",
        ))
    }
}

fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut slashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                quoted.push('"');
                slashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', slashes));
                quoted.push(ch);
                slashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

fn free_bytes(path: &Path) -> Result<u64, Error> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        free_bytes_unix(path)
    }
    #[cfg(windows)]
    {
        free_bytes_windows(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        Ok(u64::MAX / 4)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn free_bytes_unix(path: &Path) -> Result<u64, Error> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let text = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::invalid("The folder path contains an interior null."))?;
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    let rc = unsafe { libc::statvfs(text.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(Error::Io(std::io::Error::last_os_error()));
    }
    Ok((stat.f_frsize as u64).saturating_mul(stat.f_bavail as u64))
}

fn filesystem_name(path: &Path) -> String {
    #[cfg(target_os = "linux")]
    {
        linux_filesystem(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos_filesystem(path)
    }
    #[cfg(windows)]
    {
        windows_filesystem(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        "unknown".to_string()
    }
}

#[cfg(target_os = "linux")]
fn linux_filesystem(path: &Path) -> String {
    let Ok(canonical) = path.canonicalize() else {
        return "unknown".to_string();
    };
    let Ok(table) = fs::read_to_string("/proc/self/mountinfo") else {
        return "unknown".to_string();
    };
    let mut best_len = 0usize;
    let mut best = "unknown".to_string();
    for line in table.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = left.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        let mount = unescape_mount(fields[4]);
        let fstype = right.split_whitespace().next().unwrap_or("unknown");
        let mount_len = mount.as_os_str().len();
        if canonical.starts_with(&mount) && mount_len >= best_len {
            best_len = mount_len;
            best = display_filesystem(fstype);
        }
    }
    best
}

#[cfg(target_os = "linux")]
fn unescape_mount(text: &str) -> std::path::PathBuf {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let digits: String = chars.by_ref().take(3).collect();
            if let Ok(value) = u8::from_str_radix(&digits, 8) {
                out.push(value as char);
                continue;
            }
        }
        out.push(ch);
    }
    std::path::PathBuf::from(out)
}

pub fn display_filesystem(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "ext2" | "ext3" | "ext4" => "ext4".to_string(),
        "vfat" | "msdos" | "fat" | "fat32" => "FAT32".to_string(),
        "exfat" => "exFAT".to_string(),
        "ntfs" | "ntfs3" => "NTFS".to_string(),
        "apfs" => "APFS".to_string(),
        "hfs" | "hfsplus" => "HFS+".to_string(),
        "xfs" => "XFS".to_string(),
        "btrfs" => "btrfs".to_string(),
        other => other.to_string(),
    }
}

#[cfg(target_os = "macos")]
fn macos_filesystem(path: &Path) -> String {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(text) = CString::new(path.as_os_str().as_bytes()) else {
        return "unknown".to_string();
    };
    let mut stat = unsafe { std::mem::zeroed::<libc::statfs>() };
    let rc = unsafe { libc::statfs(text.as_ptr(), &mut stat) };
    if rc != 0 {
        return "unknown".to_string();
    }
    let bytes = stat.f_fstypename.map(|ch| ch as u8);
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let name = String::from_utf8_lossy(&bytes[..end]);
    display_filesystem(&name)
}

#[cfg(windows)]
fn free_bytes_windows(path: &Path) -> Result<u64, Error> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(Error::Io(std::io::Error::last_os_error()))
    } else {
        Ok(free)
    }
}

#[cfg(windows)]
fn windows_filesystem(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; 512];
    let found = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if found == 0 {
        return "unknown".to_string();
    }
    let mut name = vec![0u16; 64];
    let info = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if info == 0 {
        return "unknown".to_string();
    }
    let len = name
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(name.len());
    let text = String::from_utf16_lossy(&name[..len]);
    display_filesystem(&text)
}

#[cfg(windows)]
fn token_is_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

#[cfg(windows)]
fn relaunch_windows(parameters: Option<&str>) -> Result<(), Error> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe()?;
    let wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let wide_params =
        parameters.map(|text| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>());
    let params_ptr = wide_params
        .as_ref()
        .map(|units| units.as_ptr())
        .unwrap_or(std::ptr::null());
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            params_ptr,
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (code as isize) <= 32 {
        Err(Error::invalid(
            "Windows did not start an elevated iODD Drive Tool.",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_quoting_wraps_paths_that_contain_spaces() {
        let line = windows_argument_line(&[
            "--auto-create".into(),
            "--size".into(),
            "8 GiB".into(),
            "--output-dir".into(),
            r"D:\My Images".into(),
        ]);
        assert_eq!(
            line,
            r#"--auto-create --size "8 GiB" --output-dir "D:\My Images""#
        );
    }

    #[test]
    fn filesystem_names_map_to_the_labels_the_ui_shows() {
        assert_eq!(display_filesystem("ext4"), "ext4");
        assert_eq!(display_filesystem("vfat"), "FAT32");
        assert_eq!(display_filesystem("exfat"), "exFAT");
        assert_eq!(display_filesystem("ntfs3"), "NTFS");
        assert_eq!(display_filesystem("apfs"), "APFS");
    }
}
