//! Download a verified release and swap it into place on relaunch.
//!
//! Windows stages `<exe>.update.exe` and a hidden `cmd` helper replaces the
//! running exe after this process exits. macOS extracts the `.app` beside the
//! bundle and swaps it from a detached shell. Linux extracts the binary and
//! `rename`s it over the current executable immediately, then relaunch starts
//! that path. A directory that is not writable reports the GitHub release
//! instead of failing the process.

use crate::core::updater::{
    download_verified, expected_sha256, http_text, LatestRelease, ReleaseVersion, Target,
    UpdateError, LATEST_RELEASE_PAGE, SUMS_FILE_NAME,
};
use crate::platform::alloc::replace_file;
use crate::platform::archive::{extract_named_tar_gz, extract_zip, find_app_bundle};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug)]
pub struct StagedUpdate {
    pub version_tag: String,
    pub html_url: String,
    kind: StageKind,
}

#[derive(Clone, Debug)]
enum StageKind {
    Windows {
        staged: PathBuf,
        dest: PathBuf,
    },
    Macos {
        new_app: PathBuf,
        dest_app: PathBuf,
        work: PathBuf,
    },
    Linux {
        exe: PathBuf,
    },
}

pub enum StageOutcome {
    Ready(StagedUpdate),
    Manual {
        version_tag: String,
        url: String,
        reason: String,
    },
}

pub fn stage_release(
    app_version: &str,
    release: &LatestRelease,
) -> Result<StageOutcome, UpdateError> {
    let Some(target) = Target::current() else {
        return Ok(manual(
            release,
            "Updates are not packaged for this operating system.",
        ));
    };
    let asset_name = target.asset_name(release.version);
    let Some(asset) = release.asset(&asset_name) else {
        return Err(UpdateError::NoAsset(format!(
            "This release has no {asset_name} package."
        )));
    };
    let Some(sums) = release.asset(SUMS_FILE_NAME) else {
        return Err(UpdateError::NoAsset(
            "This release has no SHA256SUMS file.".into(),
        ));
    };
    let install = match install_location(target) {
        Ok(install) => install,
        Err(reason) => return Ok(manual(release, &reason)),
    };
    if !directory_writable(install.writable_dir()) {
        return Ok(manual(release, "The install folder is not writable."));
    }
    let sums_text = http_text(app_version, &sums.url)?;
    let Some(expected) = expected_sha256(&sums_text, &asset_name) else {
        return Err(UpdateError::Parse(format!(
            "SHA256SUMS does not list {asset_name}."
        )));
    };
    let temp_dir = std::env::temp_dir().join(format!(
        "iodd-update-{}-{}",
        std::process::id(),
        release.version.dotted()
    ));
    fs::create_dir_all(&temp_dir)?;
    let download = temp_dir.join(&asset_name);
    let staged = (|| {
        download_verified(app_version, &asset.url, &expected, &download)?;
        stage_verified(&download, &install, release).map(StageOutcome::Ready)
    })();
    let _ = fs::remove_file(&download);
    let _ = fs::remove_dir(&temp_dir);
    staged
}

pub fn open_url(url: &str) -> Result<(), UpdateError> {
    if !url.starts_with("https://") {
        return Err(UpdateError::Parse(
            "Refusing to open a link that is not HTTPS.".into(),
        ));
    }
    let mut command = open_command(url);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

impl StagedUpdate {
    pub fn relaunch(&self) -> Result<(), UpdateError> {
        match &self.kind {
            StageKind::Windows { staged, dest } => relaunch_windows(staged, dest),
            StageKind::Macos {
                new_app,
                dest_app,
                work,
            } => relaunch_macos(new_app, dest_app, work),
            StageKind::Linux { exe } => relaunch_linux(exe),
        }
    }
}

enum InstallLocation {
    WindowsExe(PathBuf),
    MacosApp { app: PathBuf },
    LinuxExe(PathBuf),
}

impl InstallLocation {
    fn writable_dir(&self) -> &Path {
        match self {
            Self::WindowsExe(exe) | Self::LinuxExe(exe) => exe.parent().unwrap_or(exe),
            Self::MacosApp { app } => app.parent().unwrap_or(app),
        }
    }
}

fn install_location(target: Target) -> Result<InstallLocation, String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    match target {
        Target::WindowsX64 | Target::WindowsArm64 => Ok(InstallLocation::WindowsExe(exe)),
        Target::LinuxX64 | Target::LinuxArm64 => {
            let exe = exe.canonicalize().unwrap_or(exe);
            Ok(InstallLocation::LinuxExe(exe))
        }
        Target::MacosArm64 | Target::MacosX64 => {
            let exe = exe.canonicalize().unwrap_or(exe);
            enclosing_app(&exe)
                .map(|app| InstallLocation::MacosApp { app })
                .ok_or_else(|| "This copy is not inside a macOS application bundle.".to_string())
        }
    }
}

fn enclosing_app(exe: &Path) -> Option<PathBuf> {
    let mut cursor = exe.parent()?;
    for _ in 0..6 {
        if cursor.extension().and_then(|ext| ext.to_str()) == Some("app") {
            return Some(cursor.to_path_buf());
        }
        cursor = cursor.parent()?;
    }
    None
}

fn directory_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".iodd-write-probe-{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn manual(release: &LatestRelease, reason: &str) -> StageOutcome {
    let url = if release.html_url.starts_with("https://") {
        release.html_url.clone()
    } else {
        LATEST_RELEASE_PAGE.to_string()
    };
    StageOutcome::Manual {
        version_tag: release.version.tag(),
        url,
        reason: format!("{reason} Open the GitHub release to update."),
    }
}

fn stage_verified(
    verified: &Path,
    install: &InstallLocation,
    release: &LatestRelease,
) -> Result<StagedUpdate, UpdateError> {
    let version_tag = release.version.tag();
    let html_url = release.html_url.clone();
    let kind = match install {
        InstallLocation::WindowsExe(exe) => stage_windows(verified, exe)?,
        InstallLocation::MacosApp { app } => stage_macos(verified, app, release.version)?,
        InstallLocation::LinuxExe(exe) => stage_linux(verified, exe)?,
    };
    Ok(StagedUpdate {
        version_tag,
        html_url,
        kind,
    })
}

fn stage_windows(verified: &Path, exe: &Path) -> Result<StageKind, UpdateError> {
    let staged = update_exe_path(exe);
    if staged.exists() {
        fs::remove_file(&staged)?;
    }
    if let Err(err) = fs::copy(verified, &staged) {
        let _ = fs::remove_file(&staged);
        return Err(err.into());
    }
    Ok(StageKind::Windows {
        staged,
        dest: exe.to_path_buf(),
    })
}

fn update_exe_path(exe: &Path) -> PathBuf {
    let mut name = exe
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("iodd-drive-tool.exe"))
        .to_os_string();
    name.push(".update.exe");
    exe.with_file_name(name)
}

fn stage_macos(
    verified: &Path,
    app: &Path,
    version: ReleaseVersion,
) -> Result<StageKind, UpdateError> {
    let parent = app
        .parent()
        .ok_or_else(|| UpdateError::Parse("The application bundle has no parent folder.".into()))?;
    let work = parent.join(format!(".iodd-update-{}", version.dotted()));
    if work.exists() {
        fs::remove_dir_all(&work)?;
    }
    fs::create_dir(&work)?;
    if let Err(err) = extract_zip(verified, &work) {
        let _ = fs::remove_dir_all(&work);
        return Err(err.into());
    }
    let Some(new_app) = find_app_bundle(&work) else {
        let _ = fs::remove_dir_all(&work);
        return Err(UpdateError::Parse(
            "The macOS update did not contain an application bundle.".into(),
        ));
    };
    Ok(StageKind::Macos {
        new_app,
        dest_app: app.to_path_buf(),
        work,
    })
}

fn stage_linux(verified: &Path, exe: &Path) -> Result<StageKind, UpdateError> {
    let tmp = exe.with_file_name(".iodd-drive-tool.new");
    if let Err(err) = extract_named_tar_gz(verified, "iodd-drive-tool", &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = replace_file(&tmp, exe) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(StageKind::Linux {
        exe: exe.to_path_buf(),
    })
}

fn relaunch_windows(staged: &Path, dest: &Path) -> Result<(), UpdateError> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        let script_path =
            std::env::temp_dir().join(format!("iodd-update-{}.cmd", std::process::id()));
        fs::write(
            &script_path,
            windows_swap_script(std::process::id(), staged, dest),
        )?;
        Command::new("cmd.exe")
            .args(["/C", &script_path.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (staged, dest);
        Err(UpdateError::Parse(
            "Windows relaunch is only available on Windows.".into(),
        ))
    }
}

fn relaunch_macos(new_app: &Path, dest_app: &Path, work: &Path) -> Result<(), UpdateError> {
    #[cfg(target_os = "macos")]
    {
        let script_path =
            std::env::temp_dir().join(format!("iodd-update-{}.sh", std::process::id()));
        fs::write(
            &script_path,
            macos_swap_script(std::process::id(), new_app, dest_app, work, &script_path),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
        }
        Command::new("/bin/sh")
            .arg(&script_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (new_app, dest_app, work);
        Err(UpdateError::Parse(
            "macOS relaunch is only available on macOS.".into(),
        ))
    }
}

fn relaunch_linux(exe: &Path) -> Result<(), UpdateError> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(exe);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: `setsid` is async-signal-safe and the closure uses no other libc calls
        // that take pointers into this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn()?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = exe;
        Err(UpdateError::Parse(
            "Linux relaunch is only available on Linux.".into(),
        ))
    }
}

fn open_command(url: &str) -> Command {
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd.exe");
        command.args(["/C", "start", "", url]);
        return command;
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("open");
        command.arg(url);
        return command;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    }
}

#[allow(dead_code)]
pub fn windows_swap_script(pid: u32, src: &Path, dst: &Path) -> String {
    let src = cmd_value(&src.to_string_lossy());
    let dst = cmd_value(&dst.to_string_lossy());
    format!(
        "@echo off\r\n\
         setlocal EnableExtensions\r\n\
         set \"PID={pid}\"\r\n\
         set \"SRC={src}\"\r\n\
         set \"DST={dst}\"\r\n\
         set /a N=0\r\n\
         :wait\r\n\
         tasklist /FI \"PID eq %PID%\" 2>NUL | find \"%PID%\" >NUL\r\n\
         if errorlevel 1 goto swap\r\n\
         set /a N=N+1\r\n\
         if %N% GEQ 150 goto swap\r\n\
         ping -n 2 127.0.0.1 >NUL\r\n\
         goto wait\r\n\
         :swap\r\n\
         set /a N=0\r\n\
         :move\r\n\
         move /Y \"%SRC%\" \"%DST%\" >NUL\r\n\
         if not errorlevel 1 goto launch\r\n\
         set /a N=N+1\r\n\
         if %N% GEQ 30 goto fail\r\n\
         ping -n 2 127.0.0.1 >NUL\r\n\
         goto move\r\n\
         :launch\r\n\
         start \"\" \"%DST%\"\r\n\
         del /F /Q \"%~f0\"\r\n\
         exit /b 0\r\n\
         :fail\r\n\
         exit /b 1\r\n"
    )
}

#[allow(dead_code)]
pub fn macos_swap_script(pid: u32, src: &Path, dst: &Path, work: &Path, script: &Path) -> String {
    let src = sh_quote(&src.to_string_lossy());
    let dst = sh_quote(&dst.to_string_lossy());
    let work = sh_quote(&work.to_string_lossy());
    let script = sh_quote(&script.to_string_lossy());
    [
        "#!/bin/sh",
        "if [ -z \"${IODD_UPDATER_CHILD:-}\" ]; then",
        "  IODD_UPDATER_CHILD=1",
        &format!("  nohup /bin/sh {script} >/dev/null 2>&1 &"),
        "  exit 0",
        "fi",
        &format!("while kill -0 {pid} 2>/dev/null; do"),
        "  sleep 0.25",
        "done",
        &format!("rm -rf -- {dst}"),
        &format!("mv -- {src} {dst}"),
        &format!("open {dst}"),
        &format!("rm -rf -- {work}"),
        &format!("rm -f -- {script}"),
        "",
    ]
    .join("\n")
}

#[allow(dead_code)]
fn cmd_value(text: &str) -> String {
    text.replace('%', "%%").replace('"', "")
}

#[allow(dead_code)]
fn sh_quote(text: &str) -> String {
    let escaped = text.replace('\'', r"'\''");
    format!("'{escaped}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_helper_retries_the_move_then_starts_the_new_exe() {
        let script = windows_swap_script(
            4242,
            Path::new(r"C:\Tools\iodd-drive-tool.exe.update.exe"),
            Path::new(r"C:\Tools\iodd-drive-tool.exe"),
        );
        assert!(script.contains("PID=4242"));
        assert!(script.contains(r"C:\Tools\iodd-drive-tool.exe.update.exe"));
        assert!(script.contains("move /Y"));
        assert!(script.contains("if %N% GEQ 30 goto fail"));
        assert!(script.contains("start \"\" \"%DST%\""));
        assert!(script.contains("del /F /Q \"%~f0\""));
    }

    #[test]
    fn macos_helper_waits_swaps_and_opens_the_bundle() {
        let script = macos_swap_script(
            7,
            Path::new("/tmp/New.app"),
            Path::new("/Applications/iODD Drive Tool.app"),
            Path::new("/Applications/.iodd-update"),
            Path::new("/tmp/iodd-update.sh"),
        );
        assert!(script.contains("kill -0 7"));
        assert!(script.contains("'/Applications/iODD Drive Tool.app'"));
        assert!(script.contains("mv --"));
        assert!(script.contains("open "));
        assert!(script.contains("IODD_UPDATER_CHILD"));
    }

    #[test]
    fn windows_update_path_keeps_the_exe_suffix() {
        let path = update_exe_path(Path::new("iodd-drive-tool.exe"));
        assert_eq!(path.file_name().unwrap(), "iodd-drive-tool.exe.update.exe");
    }
}
