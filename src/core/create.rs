use crate::core::error::Error;
use crate::core::limits::{FLOPPY_144_BYTES, MAX_DISK_BYTES, MIB, MIN_DISK_BYTES, SECTOR_BYTES};
use crate::core::names::{file_name, normalize_stem, validate_stem};
use crate::core::progress::Progress;
use crate::core::validate::{ImageKind, VolumeFacts};
use crate::core::vhd::VhdFooter;
use crate::platform::{extent_report, volume_facts, write_preallocated, ExtentReport};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Debug)]
pub struct CreateRequest {
    pub kind: ImageKind,
    pub virtual_bytes: u64,
    pub directory: PathBuf,
    pub stem: String,
    pub overwrite: bool,
}

#[derive(Clone, Debug)]
pub struct CreateOutcome {
    pub path: PathBuf,
    pub file_bytes: u64,
    pub virtual_bytes: u64,
    pub fragments: Option<ExtentReport>,
    pub fragment_error: Option<String>,
}

/// First bytes zeroed on the fast NTFS path, so a stale MBR cannot survive.
pub const FAST_HEAD_BYTES: u64 = 2 * MIB;
/// Last bytes of the virtual disk zeroed on the fast path, ahead of the footer.
pub const FAST_TAIL_BYTES: u64 = 64 * 1024;

/// One contiguous span that the fast path overwrites with zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub len: u64,
}

/// Checkbox state for "Run as admin? (faster image creation)".
///
/// `checked` is forced when `enabled` is false. When the box is enabled, `checked`
/// is only the default for a fresh form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FastCreateChoice {
    pub checked: bool,
    pub enabled: bool,
}

pub fn is_ntfs(filesystem: &str) -> bool {
    filesystem.trim().eq_ignore_ascii_case("ntfs")
}

pub fn fast_create_choice(windows: bool, filesystem: &str, elevated: bool) -> FastCreateChoice {
    if windows && is_ntfs(filesystem) && elevated {
        FastCreateChoice {
            checked: true,
            enabled: false,
        }
    } else if windows && is_ntfs(filesystem) {
        FastCreateChoice {
            checked: false,
            enabled: true,
        }
    } else {
        FastCreateChoice {
            checked: false,
            enabled: false,
        }
    }
}

/// Head and tail of the virtual disk. The ranges never include the VHD footer.
pub fn fast_zero_ranges(virtual_bytes: u64) -> Vec<ByteRange> {
    if virtual_bytes == 0 {
        return Vec::new();
    }
    let head = virtual_bytes.min(FAST_HEAD_BYTES);
    let tail = virtual_bytes.min(FAST_TAIL_BYTES);
    let tail_start = virtual_bytes - tail;
    if tail_start <= head {
        vec![ByteRange {
            start: 0,
            len: virtual_bytes,
        }]
    } else {
        vec![
            ByteRange {
                start: 0,
                len: head,
            },
            ByteRange {
                start: tail_start,
                len: tail,
            },
        ]
    }
}

/// Create a blank iODD image. The file is preallocated, filled with zeros,
/// and given a fixed VHD footer for `.vhd` and `.rmd`. Nothing is formatted.
pub fn create_blank_image<F: FnMut(Progress) + ?Sized>(
    request: &CreateRequest,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<CreateOutcome, Error> {
    create_image(request, false, cancel, progress)
}

/// Same as [`create_blank_image`], but on elevated Windows try `SetFileValidData`
/// and only zero the head and tail. Any failure falls back to a full zero fill.
pub fn create_blank_image_fast<F: FnMut(Progress) + ?Sized>(
    request: &CreateRequest,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<CreateOutcome, Error> {
    create_image(request, true, cancel, progress)
}

fn create_image<F: FnMut(Progress) + ?Sized>(
    request: &CreateRequest,
    fast: bool,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<CreateOutcome, Error> {
    let prepared = prepare(request)?;
    let facts = volume_facts(&request.directory, &prepared.path)?;
    check_volume(
        &facts,
        prepared.file_bytes,
        request.overwrite,
        &prepared.path,
    )?;

    let virtual_bytes = prepared.virtual_bytes;
    let file_bytes = prepared.file_bytes;
    let kind = request.kind;
    let written = write_preallocated(
        &request.directory,
        &prepared.file_name,
        file_bytes,
        request.overwrite,
        cancel,
        progress,
        |file, progress| {
            write_image(
                file,
                kind,
                virtual_bytes,
                file_bytes,
                fast,
                cancel,
                progress,
            )
        },
    )?;
    // If the allocator still split this new image, slide it into one free run.
    // This never relocates any other file.
    crate::platform::try_move_new_file_contiguous(&written);

    let (fragments, fragment_error) = match extent_report(&written) {
        Ok(report) => (Some(report), None),
        Err(err) => (None, Some(err.to_string())),
    };
    Ok(CreateOutcome {
        path: written,
        file_bytes,
        virtual_bytes,
        fragments,
        fragment_error,
    })
}

struct Prepared {
    file_name: String,
    path: PathBuf,
    virtual_bytes: u64,
    file_bytes: u64,
}

fn prepare(request: &CreateRequest) -> Result<Prepared, Error> {
    let stem = normalize_stem(&request.stem);
    validate_stem(&stem).map_err(Error::invalid)?;
    let virtual_bytes = match request.kind {
        ImageKind::Floppy => {
            if request.virtual_bytes != FLOPPY_144_BYTES {
                return Err(Error::invalid(
                    "Floppy images are fixed at 1,474,560 bytes.",
                ));
            }
            FLOPPY_144_BYTES
        }
        ImageKind::Flash | ImageKind::Hard => {
            if request.virtual_bytes < MIN_DISK_BYTES || request.virtual_bytes > MAX_DISK_BYTES {
                return Err(Error::invalid(
                    "Disk images must be from 1 MiB through 2040 GiB.",
                ));
            }
            if !request.virtual_bytes.is_multiple_of(MIB)
                || !request.virtual_bytes.is_multiple_of(SECTOR_BYTES)
            {
                return Err(Error::invalid("Disk images must be a whole number of MiB."));
            }
            request.virtual_bytes
        }
    };
    let footer = if request.kind == ImageKind::Floppy {
        0
    } else {
        crate::core::vhd::VHD_FOOTER_LEN as u64
    };
    let file_name = file_name(&stem, request.kind.extension());
    let path = request.directory.join(&file_name);
    Ok(Prepared {
        file_name,
        path,
        virtual_bytes,
        file_bytes: virtual_bytes + footer,
    })
}

fn check_volume(
    facts: &VolumeFacts,
    file_bytes: u64,
    overwrite: bool,
    destination: &Path,
) -> Result<(), Error> {
    if facts.destination_exists && !overwrite {
        return Err(Error::AlreadyExists(destination.to_path_buf()));
    }
    if !facts.exists {
        return Err(Error::invalid("Choose a save folder that exists."));
    }
    if facts.destination_is_dir {
        return Err(Error::invalid(
            "A folder with that name is already in the save location.",
        ));
    }
    if !facts.destination_exists && facts.entries >= crate::core::limits::FOLDER_LIMIT {
        return Err(Error::invalid(
            "This folder already has 32 items, which is the iODD per-folder limit.",
        ));
    }
    if crate::core::validate::is_fat(&facts.filesystem)
        && file_bytes >= crate::core::limits::FAT_MAX_FILE_BYTES
    {
        return Err(Error::invalid(
            "This file is 4 GiB or larger, and FAT32 cannot store it.",
        ));
    }
    if file_bytes > facts.free_bytes {
        return Err(Error::invalid(
            "The image is larger than the free space on this volume.",
        ));
    }
    Ok(())
}

fn write_image<F: FnMut(Progress) + ?Sized>(
    file: &mut File,
    kind: ImageKind,
    virtual_bytes: u64,
    file_bytes: u64,
    fast: bool,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    if fast && crate::platform::try_set_valid_data(file, file_bytes).is_ok() {
        return write_fast_regions(file, kind, virtual_bytes, file_bytes, cancel, progress);
    }
    file.seek(SeekFrom::Start(0))?;
    progress(Progress::new(0, file_bytes, "Writing zeros"));
    crate::core::copy::write_zeros(
        file,
        virtual_bytes,
        0,
        file_bytes,
        "Writing zeros",
        cancel,
        progress,
    )?;
    if kind != ImageKind::Floppy {
        progress(Progress::new(
            virtual_bytes,
            file_bytes,
            "Writing VHD footer",
        ));
        let footer = VhdFooter::fixed_now(virtual_bytes).to_bytes();
        file.write_all(&footer)?;
        progress(Progress::new(file_bytes, file_bytes, "Writing VHD footer"));
    }
    Ok(())
}

fn write_fast_regions<F: FnMut(Progress) + ?Sized>(
    file: &mut File,
    kind: ImageKind,
    virtual_bytes: u64,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let mut written = 0u64;
    for range in fast_zero_ranges(virtual_bytes) {
        file.seek(SeekFrom::Start(range.start))?;
        crate::core::copy::write_zeros(
            file,
            range.len,
            written,
            file_bytes,
            "Writing zeros",
            cancel,
            progress,
        )?;
        written = written.saturating_add(range.len);
    }
    if kind != ImageKind::Floppy {
        file.seek(SeekFrom::Start(virtual_bytes))?;
        progress(Progress::new(
            virtual_bytes,
            file_bytes,
            "Writing VHD footer",
        ));
        let footer = VhdFooter::fixed_now(virtual_bytes).to_bytes();
        file.write_all(&footer)?;
    }
    progress(Progress::new(file_bytes, file_bytes, "Writing VHD footer"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_checkbox_matches_the_windows_ntfs_matrix() {
        assert_eq!(
            fast_create_choice(true, "NTFS", true),
            FastCreateChoice {
                checked: true,
                enabled: false
            }
        );
        assert_eq!(
            fast_create_choice(true, "ntfs", false),
            FastCreateChoice {
                checked: false,
                enabled: true
            }
        );
        for (windows, fs, elevated) in [
            (true, "exFAT", true),
            (true, "FAT32", false),
            (true, "", false),
            (false, "NTFS", true),
            (false, "NTFS", false),
            (false, "ext4", false),
            (false, "APFS", true),
        ] {
            assert_eq!(
                fast_create_choice(windows, fs, elevated),
                FastCreateChoice {
                    checked: false,
                    enabled: false
                },
                "{windows} {fs} elevated={elevated}"
            );
        }
    }

    #[test]
    fn fast_zero_ranges_cover_head_and_tail_before_the_footer() {
        let eight_gib = 8 * 1024 * 1024 * 1024;
        let ranges = fast_zero_ranges(eight_gib);
        assert_eq!(
            ranges,
            vec![
                ByteRange {
                    start: 0,
                    len: FAST_HEAD_BYTES
                },
                ByteRange {
                    start: eight_gib - FAST_TAIL_BYTES,
                    len: FAST_TAIL_BYTES
                },
            ]
        );
        assert!(ranges
            .iter()
            .all(|range| range.start + range.len <= eight_gib));

        let small = MIB;
        assert_eq!(
            fast_zero_ranges(small),
            vec![ByteRange {
                start: 0,
                len: small
            }]
        );
        let abut = FAST_HEAD_BYTES + FAST_TAIL_BYTES;
        assert_eq!(
            fast_zero_ranges(abut),
            vec![ByteRange {
                start: 0,
                len: abut
            }]
        );
        let split = abut + 1;
        let ranges = fast_zero_ranges(split);
        assert_eq!(ranges[0].len, FAST_HEAD_BYTES);
        assert_eq!(ranges[1].start, split - FAST_TAIL_BYTES);
        assert!(ranges[0].start + ranges[0].len < ranges[1].start);
    }
}
