#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if !iodd_drive_tool::cli::wants_gui(&args) {
        return match iodd_drive_tool::cli::run(&args) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("iodd-drive-tool: {err}");
                std::process::ExitCode::from(1)
            }
        };
    }
    match iodd_drive_tool::app::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            let message = err.to_string();
            eprintln!("iodd-drive-tool: {message}");
            let _ = rfd::MessageDialog::new()
                .set_title("iODD Drive Tool")
                .set_description(&message)
                .set_level(rfd::MessageLevel::Error)
                .show();
            std::process::ExitCode::from(1)
        }
    }
}
