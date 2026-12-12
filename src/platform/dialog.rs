//! Folder picker used by the Create and Convert tabs.
//!
//! On Linux the XDG portal dialog often never appears in a plain X11 session.
//! Zenity and KDialog open a real folder window there. If none of them can
//! run, the click reports that instead of returning quietly. Windows and macOS
//! keep the native dialog.

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderPick {
    Selected(PathBuf),
    Cancelled,
    Unavailable(String),
}

const PICKER_UNAVAILABLE: &str =
    "Could not open a folder picker. Type the folder path into the text box.";

pub fn pick_folder(title: &str, start: Option<&Path>) -> FolderPick {
    #[cfg(target_os = "linux")]
    {
        pick_folder_linux(title, start)
    }
    #[cfg(not(target_os = "linux"))]
    {
        pick_folder_native(title, start)
    }
}

#[cfg(not(target_os = "linux"))]
fn pick_folder_native(title: &str, start: Option<&Path>) -> FolderPick {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(start) = start.filter(|path| path.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    let picked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dialog.pick_folder()));
    match picked {
        Ok(Some(path)) => FolderPick::Selected(path),
        Ok(None) => FolderPick::Cancelled,
        Err(_) => FolderPick::Unavailable(PICKER_UNAVAILABLE.to_string()),
    }
}

#[cfg(target_os = "linux")]
fn pick_folder_linux(title: &str, start: Option<&Path>) -> FolderPick {
    if tool_exists("zenity") {
        match run_tool("zenity", &zenity_folder_args(title, start)) {
            ToolRun::Selected(path) => return FolderPick::Selected(path),
            ToolRun::Cancelled => return FolderPick::Cancelled,
            ToolRun::Failed(_) => {}
        }
    }
    if tool_exists("kdialog") {
        match run_tool("kdialog", &kdialog_folder_args(title, start)) {
            ToolRun::Selected(path) => return FolderPick::Selected(path),
            ToolRun::Cancelled => return FolderPick::Cancelled,
            ToolRun::Failed(_) => {}
        }
    }
    match pick_folder_portal(title, start) {
        FolderPick::Cancelled => FolderPick::Unavailable(PICKER_UNAVAILABLE.to_string()),
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn pick_folder_portal(title: &str, start: Option<&Path>) -> FolderPick {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(start) = start.filter(|path| path.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    let picked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dialog.pick_folder()));
    match picked {
        Ok(Some(path)) => FolderPick::Selected(path),
        Ok(None) => FolderPick::Cancelled,
        Err(_) => FolderPick::Unavailable(PICKER_UNAVAILABLE.to_string()),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn zenity_folder_args(title: &str, start: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--file-selection".to_string(),
        "--directory".to_string(),
        "--title".to_string(),
        title.to_string(),
    ];
    if let Some(start) = start.filter(|path| path.is_dir()) {
        let mut shown = start.to_string_lossy().into_owned();
        if !shown.ends_with('/') {
            shown.push('/');
        }
        args.push("--filename".to_string());
        args.push(shown);
    }
    args
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn kdialog_folder_args(title: &str, start: Option<&Path>) -> Vec<String> {
    let mut args = vec!["--getexistingdirectory".to_string()];
    match start.filter(|path| path.is_dir()) {
        Some(start) => args.push(start.to_string_lossy().into_owned()),
        None => args.push(".".to_string()),
    }
    args.push("--title".to_string());
    args.push(title.to_string());
    args
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToolRun {
    Selected(PathBuf),
    Cancelled,
    Failed(String),
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn interpret_dialog_exit(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> ToolRun {
    let path = selection_from_stdout(stdout);
    if code == Some(0) {
        return match path {
            Some(path) => ToolRun::Selected(path),
            None => ToolRun::Failed(PICKER_UNAVAILABLE.to_string()),
        };
    }
    let err = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if code == Some(1) && path.is_none() && !dialog_failed(&err) {
        return ToolRun::Cancelled;
    }
    if path.is_some() && code == Some(1) {
        return ToolRun::Cancelled;
    }
    ToolRun::Failed(PICKER_UNAVAILABLE.to_string())
}

#[cfg(any(target_os = "linux", test))]
fn dialog_failed(stderr: &str) -> bool {
    stderr.contains("display")
        || stderr.contains("cannot open")
        || stderr.contains("gtk")
        || stderr.contains("error")
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn selection_from_stdout(stdout: &[u8]) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(stdout);
    let path = text.trim();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

#[cfg(target_os = "linux")]
fn tool_exists(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

#[cfg(target_os = "linux")]
fn run_tool(program: &str, args: &[String]) -> ToolRun {
    match Command::new(program).args(args).output() {
        Ok(output) => interpret_dialog_exit(output.status.code(), &output.stdout, &output.stderr),
        Err(_) => ToolRun::Failed(PICKER_UNAVAILABLE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenity_folder_arguments_request_a_directory() {
        let start = std::env::temp_dir();
        let args = zenity_folder_args("Output folder", Some(&start));
        assert_eq!(
            &args[..4],
            [
                "--file-selection",
                "--directory",
                "--title",
                "Output folder"
            ]
        );
        assert_eq!(args[4], "--filename");
        assert!(args[5].ends_with('/'));
        assert_eq!(
            zenity_folder_args("Output folder", Some(Path::new("/no/such/folder"))),
            vec![
                "--file-selection",
                "--directory",
                "--title",
                "Output folder"
            ]
        );
    }

    #[test]
    fn kdialog_folder_arguments_include_the_start_directory() {
        let start = std::env::temp_dir();
        let args = kdialog_folder_args("Save folder", Some(&start));
        assert_eq!(args[0], "--getexistingdirectory");
        assert_eq!(args[1], start.to_string_lossy());
        assert_eq!(&args[2..], ["--title", "Save folder"]);
    }

    #[test]
    fn dialog_exit_status_distinguishes_cancel_from_failure() {
        assert_eq!(
            interpret_dialog_exit(Some(0), b"/tmp/out\n", b""),
            ToolRun::Selected(PathBuf::from("/tmp/out"))
        );
        assert_eq!(interpret_dialog_exit(Some(1), b"", b""), ToolRun::Cancelled);
        assert!(matches!(
            interpret_dialog_exit(Some(1), b"", b"cannot open display"),
            ToolRun::Failed(_)
        ));
        assert_eq!(selection_from_stdout(b"  \n"), None);
    }
}
