//! Headless commands used by the test harness and by scripts.
//!
//! With no arguments the program opens the window. `create`, `inspect`,
//! `convert`, and `fragments` stay on the command line so CI can exercise the
//! same library the window uses without a display.

use crate::core::convert::{converted_output_bytes, execute_conversion, ConvertOp, ConvertRequest};
use crate::core::create::{create_blank_image, CreateRequest};
use crate::core::detect::inspect_file;
use crate::core::error::Error;
use crate::core::limits::FLOPPY_144_BYTES;
use crate::core::size::parse_size;
use crate::core::validate::ImageKind;
use crate::platform::{clear_for_conversion, consolidate_new_image, extent_report, ClearStatus};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const HELP: &str = "\
iodd-drive-tool --gui
iodd-drive-tool create --kind flash|hard|floppy --output-dir DIR --name NAME [--size SIZE] [--overwrite]
iodd-drive-tool inspect FILE
iodd-drive-tool convert FILE --op rename-vhd|rename-rmd|rename-ima|to-vhd|to-rmd|to-dsk|rewrite --output-dir DIR --name NAME [--overwrite] [--clear-space | --no-clear-space]
iodd-drive-tool fragments FILE
iodd-drive-tool --version
";

pub fn wants_gui(args: &[String]) -> bool {
    matches!(
        args.get(1).map(String::as_str),
        None | Some("--gui") | Some("--auto-create")
    )
}

/// Fields the elevated process restores before it creates the image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoCreate {
    pub kind: ImageKind,
    pub size_text: String,
    pub directory: PathBuf,
    pub stem: String,
    pub clear_space: bool,
}

pub fn parse_auto_create(args: &[String]) -> Result<Option<AutoCreate>, Error> {
    if !args.iter().any(|arg| arg == "--auto-create") {
        return Ok(None);
    }
    let kind = parse_kind(required(args, "--kind")?.as_str())?;
    let size_text = required(args, "--size")?;
    let directory = PathBuf::from(required(args, "--output-dir")?);
    let stem = required(args, "--name")?;
    let clear_space = !flag(args, "--no-clear-space");
    Ok(Some(AutoCreate {
        kind,
        size_text,
        directory,
        stem,
        clear_space,
    }))
}

pub fn auto_create_args(auto: &AutoCreate) -> Vec<String> {
    let kind = match auto.kind {
        ImageKind::Flash => "flash",
        ImageKind::Hard => "hard",
        ImageKind::Floppy => "floppy",
    };
    vec![
        "--auto-create".into(),
        "--kind".into(),
        kind.into(),
        "--size".into(),
        auto.size_text.clone(),
        "--output-dir".into(),
        auto.directory.display().to_string(),
        "--name".into(),
        auto.stem.clone(),
        if auto.clear_space {
            "--clear-space".into()
        } else {
            "--no-clear-space".into()
        },
    ]
}

pub fn run(args: &[String]) -> Result<(), Error> {
    match args.get(1).map(String::as_str) {
        Some("create") => cmd_create(&args[2..]),
        Some("inspect") => cmd_inspect(&args[2..]),
        Some("convert") => cmd_convert(&args[2..]),
        Some("fragments") => cmd_fragments(&args[2..]),
        Some("--version") | Some("version") => {
            println!("{}", crate::version());
            Ok(())
        }
        Some("--help") | Some("help") | Some("-h") => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(Error::invalid(format!(
            "Unknown command '{other}'. Run iodd-drive-tool --help."
        ))),
        None => Err(Error::invalid("Missing command.")),
    }
}

fn cmd_create(args: &[String]) -> Result<(), Error> {
    let kind = parse_kind(required(args, "--kind")?.as_str())?;
    let directory = PathBuf::from(required(args, "--output-dir")?);
    let stem = required(args, "--name")?;
    let virtual_bytes = if kind == ImageKind::Floppy {
        FLOPPY_144_BYTES
    } else {
        parse_size(&required(args, "--size")?)
            .map_err(|err| Error::invalid(err.to_string()))?
            .rounded_bytes
    };
    let outcome = create_blank_image(
        &CreateRequest {
            kind,
            virtual_bytes,
            directory,
            stem,
            overwrite: flag(args, "--overwrite"),
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )?;
    println!("created: {}", outcome.path.display());
    println!("bytes: {}", outcome.file_bytes);
    print_fragments(&outcome.path);
    Ok(())
}

fn cmd_inspect(args: &[String]) -> Result<(), Error> {
    let path = PathBuf::from(
        args.first()
            .cloned()
            .ok_or_else(|| Error::invalid("inspect needs a file path."))?,
    );
    let inspection = inspect_file(&path)?;
    println!("format: {}", inspection.format.label());
    println!("virtual-size: {}", inspection.virtual_size);
    println!("payload: {}", inspection.payload.label());
    println!("role: {}", inspection.role.label());
    print_fragments(&path);
    Ok(())
}

/// `true` unless `--no-clear-space` is set. `--clear-space` is the explicit default.
pub fn convert_requests_clear(args: &[String]) -> Result<bool, Error> {
    let on = flag(args, "--clear-space");
    let off = flag(args, "--no-clear-space");
    if on && off {
        return Err(Error::invalid(
            "Pass only one of --clear-space and --no-clear-space.",
        ));
    }
    Ok(!off)
}

fn cmd_convert(args: &[String]) -> Result<(), Error> {
    let clear_space = convert_requests_clear(args)?;
    let source = PathBuf::from(
        args.iter()
            .find(|arg| !arg.starts_with("--"))
            .cloned()
            .ok_or_else(|| Error::invalid("convert needs a source file."))?,
    );
    let op = parse_op(required(args, "--op")?.as_str())?;
    let request = ConvertRequest {
        source,
        op,
        output_dir: PathBuf::from(required(args, "--output-dir")?),
        output_stem: required(args, "--name")?,
        overwrite: flag(args, "--overwrite"),
    };
    let clear_label = prepare_convert_space(&request, clear_space)?;
    let outcome = execute_conversion(&request, &AtomicBool::new(false), &mut |_| {})?;
    if request.op.writes_new_file(&request.source, &outcome.path) {
        let pin = if outcome.path == request.source {
            None
        } else {
            Some(request.source.as_path())
        };
        consolidate_new_image(&outcome.path, pin);
    }
    println!("wrote: {}", outcome.path.display());
    println!("clear-space: {clear_label}");
    print_fragments(&outcome.path);
    Ok(())
}

fn prepare_convert_space(
    request: &ConvertRequest,
    clear_space: bool,
) -> Result<&'static str, Error> {
    if !clear_space {
        return Ok("off");
    }
    let inspection = inspect_file(&request.source)?;
    let stem = crate::core::names::normalize_stem(&request.output_stem);
    crate::core::names::validate_stem(&stem).map_err(Error::invalid)?;
    let extension = request.op.extension(&inspection.extension);
    let destination = request
        .output_dir
        .join(crate::core::names::file_name(&stem, extension));
    if !request.op.writes_new_file(&request.source, &destination) {
        return Ok("not-needed");
    }
    let needed = converted_output_bytes(&inspection, &request.op)?;
    match clear_for_conversion(
        &request.output_dir,
        needed,
        &request.source,
        &AtomicBool::new(false),
        &mut |_| {},
    )? {
        ClearStatus::Ready { .. } => Ok("ready"),
        ClearStatus::UnableToClear { reason, .. } if clear_space_unsupported(&reason) => {
            Ok("skipped")
        }
        ClearStatus::UnableToClear { reason, .. } => Err(Error::invalid(format!(
            "{reason} Pass --no-clear-space to convert anyway."
        ))),
        ClearStatus::NeedsElevation { reason } => Err(Error::NeedsElevation(format!(
            "{reason} Pass --no-clear-space to convert anyway."
        ))),
    }
}

fn clear_space_unsupported(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("only available on windows") || reason.contains("drive letter")
}

fn cmd_fragments(args: &[String]) -> Result<(), Error> {
    let path = PathBuf::from(
        args.first()
            .cloned()
            .ok_or_else(|| Error::invalid("fragments needs a file path."))?,
    );
    print_fragments(&path);
    Ok(())
}

fn print_fragments(path: &Path) {
    match extent_report(path) {
        Ok(report) => {
            println!("fragments: {}", report.summary());
            println!("extents: {}", report.extents);
            println!(
                "contiguous: {}",
                if report.contiguous { "yes" } else { "no" }
            );
        }
        Err(err) => {
            println!("fragments: unavailable");
            println!("fragment-error: {err}");
        }
    }
}

fn parse_kind(text: &str) -> Result<ImageKind, Error> {
    match text {
        "flash" | "rmd" => Ok(ImageKind::Flash),
        "hard" | "vhd" => Ok(ImageKind::Hard),
        "floppy" | "ima" => Ok(ImageKind::Floppy),
        _ => Err(Error::invalid(
            "Kind must be flash, hard, or floppy.".to_string(),
        )),
    }
}

fn parse_op(text: &str) -> Result<ConvertOp, Error> {
    match text {
        "rename-vhd" => Ok(ConvertOp::Rename {
            extension: "vhd".into(),
        }),
        "rename-rmd" => Ok(ConvertOp::Rename {
            extension: "rmd".into(),
        }),
        "rename-ima" => Ok(ConvertOp::Rename {
            extension: "ima".into(),
        }),
        "to-vhd" => Ok(ConvertOp::WriteFixed {
            extension: "vhd".into(),
        }),
        "to-rmd" => Ok(ConvertOp::WriteFixed {
            extension: "rmd".into(),
        }),
        "to-dsk" => Ok(ConvertOp::WriteRawDsk),
        "rewrite" => Ok(ConvertOp::RewriteContiguous),
        _ => Err(Error::invalid(
            "Unknown --op. See iodd-drive-tool --help.".to_string(),
        )),
    }
}

fn required(args: &[String], name: &str) -> Result<String, Error> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
        .ok_or_else(|| Error::invalid(format!("Missing {name}.")))
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_create_round_trips_the_pending_form() {
        let pending = AutoCreate {
            kind: ImageKind::Hard,
            size_text: "8 GiB".into(),
            directory: PathBuf::from(r"D:\My Images"),
            stem: "VirtualDrive".into(),
            clear_space: false,
        };
        let mut args = vec!["iodd-drive-tool".into()];
        args.extend(auto_create_args(&pending));
        assert!(wants_gui(&args));
        assert!(!wants_gui(&["iodd-drive-tool".into(), "create".into()]));
        let parsed = parse_auto_create(&args).unwrap().unwrap();
        assert_eq!(parsed, pending);
    }

    #[test]
    fn convert_clear_space_defaults_on_and_rejects_both_flags() {
        assert!(
            convert_requests_clear(&["disk.vhd".into(), "--op".into(), "to-dsk".into()]).unwrap()
        );
        assert!(convert_requests_clear(&["--clear-space".into()]).unwrap());
        assert!(!convert_requests_clear(&["--no-clear-space".into()]).unwrap());
        assert!(
            convert_requests_clear(&["--clear-space".into(), "--no-clear-space".into()]).is_err()
        );
    }
}
