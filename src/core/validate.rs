use crate::core::limits::{FAT_MAX_FILE_BYTES, FLOPPY_144_BYTES, FOLDER_LIMIT};
use crate::core::names::{file_name, normalize_stem, validate_stem};
use crate::core::size::{format_bytes, parse_size, ParsedSize};
use crate::core::vhd::VHD_FOOTER_LEN;

/// What the Create tab is asking to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    /// Fixed VHD bytes saved as `.rmd` (removable flash).
    Flash,
    /// Fixed VHD bytes saved as `.vhd` (fixed hard disk).
    Hard,
    /// Raw 1.44 MB floppy saved as `.ima`.
    Floppy,
}

impl ImageKind {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Hard,
            2 => Self::Floppy,
            _ => Self::Flash,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Flash => "rmd",
            Self::Hard => "vhd",
            Self::Floppy => "ima",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Flash => "Flash drive",
            Self::Hard => "Hard drive",
            Self::Floppy => "Floppy",
        }
    }
}

/// Strings from the Create tab.
#[derive(Clone, Debug)]
pub struct CreateForm {
    pub kind: ImageKind,
    pub size_text: String,
    pub directory: String,
    pub stem: String,
}

/// Host facts the validator needs. The platform layer fills this in.
#[derive(Clone, Debug)]
pub struct VolumeFacts {
    pub exists: bool,
    pub free_bytes: u64,
    pub filesystem: String,
    pub entries: usize,
    pub destination_exists: bool,
    pub destination_is_dir: bool,
}

/// Live Create-tab state.
#[derive(Clone, Debug)]
pub struct Validation {
    pub ok: bool,
    pub message: String,
    pub byte_label: String,
    pub extension: &'static str,
    pub virtual_bytes: u64,
    pub file_bytes: u64,
    pub stem: String,
    pub rounded_up: bool,
}

pub fn validate_create(form: &CreateForm, volume: Option<&VolumeFacts>) -> Validation {
    let extension = form.kind.extension();
    let stem = normalize_stem(&form.stem);
    let mut validation = Validation {
        ok: false,
        message: String::new(),
        byte_label: String::new(),
        extension,
        virtual_bytes: 0,
        file_bytes: 0,
        stem,
        rounded_up: false,
    };

    if let Err(message) = validate_stem(&validation.stem) {
        validation.message = message;
        return finish_size(form, validation);
    }

    let sized = match size_for(form) {
        Ok(sized) => sized,
        Err(message) => {
            validation.message = message;
            return validation;
        }
    };
    validation.virtual_bytes = sized.virtual_bytes;
    validation.file_bytes = sized.file_bytes;
    validation.rounded_up = sized.rounded_up;
    validation.byte_label = byte_label(&sized);

    if let Some(message) = volume_problem(volume, &validation, sized.file_bytes) {
        validation.message = message;
        return validation;
    }

    validation.ok = true;
    validation
}

struct Sized {
    virtual_bytes: u64,
    file_bytes: u64,
    rounded_up: bool,
}

fn size_for(form: &CreateForm) -> Result<Sized, String> {
    if form.kind == ImageKind::Floppy {
        return Ok(Sized {
            virtual_bytes: FLOPPY_144_BYTES,
            file_bytes: FLOPPY_144_BYTES,
            rounded_up: false,
        });
    }
    let parsed = parse_size(&form.size_text).map_err(|err| err.to_string())?;
    Ok(sized_from_parsed(parsed, true))
}

fn sized_from_parsed(parsed: ParsedSize, with_footer: bool) -> Sized {
    let footer = if with_footer {
        VHD_FOOTER_LEN as u64
    } else {
        0
    };
    Sized {
        virtual_bytes: parsed.rounded_bytes,
        file_bytes: parsed.rounded_bytes + footer,
        rounded_up: parsed.rounded_bytes != parsed.requested_bytes,
    }
}

fn finish_size(form: &CreateForm, mut validation: Validation) -> Validation {
    if let Ok(sized) = size_for(form) {
        validation.virtual_bytes = sized.virtual_bytes;
        validation.file_bytes = sized.file_bytes;
        validation.rounded_up = sized.rounded_up;
        validation.byte_label = byte_label(&sized);
    }
    validation
}

fn byte_label(sized: &Sized) -> String {
    if sized.rounded_up {
        format!(
            "{} bytes (rounded up to the next MiB)",
            format_bytes(sized.virtual_bytes)
        )
    } else {
        format!("{} bytes", format_bytes(sized.virtual_bytes))
    }
}

fn volume_problem(
    volume: Option<&VolumeFacts>,
    validation: &Validation,
    file_bytes: u64,
) -> Option<String> {
    let volume = volume?;
    if validation.stem.is_empty() {
        return None;
    }
    let directory = volume;
    if !directory.exists {
        return Some("Choose a save folder that exists.".to_string());
    }
    if directory.destination_is_dir {
        return Some("A folder with that name is already in the save location.".to_string());
    }
    if !directory.destination_exists && directory.entries >= FOLDER_LIMIT {
        return Some(format!(
            "This folder already has {FOLDER_LIMIT} items, which is the iODD per-folder limit."
        ));
    }
    if is_fat(&directory.filesystem) && file_bytes >= FAT_MAX_FILE_BYTES {
        return Some("This file is 4 GiB or larger, and FAT32 cannot store it.".to_string());
    }
    if file_bytes > directory.free_bytes {
        return Some("The image is larger than the free space on this volume.".to_string());
    }
    None
}

pub fn is_fat(filesystem: &str) -> bool {
    let lower = filesystem.to_ascii_lowercase();
    lower.contains("fat") && !lower.contains("exfat")
}

pub fn destination_name(stem: &str, extension: &str) -> String {
    file_name(stem, extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(kind: ImageKind, size: &str, stem: &str) -> CreateForm {
        CreateForm {
            kind,
            size_text: size.to_string(),
            directory: "/tmp".to_string(),
            stem: stem.to_string(),
        }
    }

    fn volume(free: u64, fs: &str, entries: usize, exists_file: bool) -> VolumeFacts {
        VolumeFacts {
            exists: true,
            free_bytes: free,
            filesystem: fs.to_string(),
            entries,
            destination_exists: exists_file,
            destination_is_dir: false,
        }
    }

    #[test]
    fn floppy_is_locked_to_144() {
        let result = validate_create(&form(ImageKind::Floppy, "999 GiB", "Disk"), None);
        assert!(result.ok);
        assert_eq!(result.virtual_bytes, FLOPPY_144_BYTES);
        assert_eq!(result.file_bytes, FLOPPY_144_BYTES);
        assert_eq!(result.extension, "ima");
        assert_eq!(result.byte_label, "1,474,560 bytes");
    }

    #[test]
    fn vhd_file_includes_the_footer() {
        let result = validate_create(&form(ImageKind::Hard, "1 MiB", "disk.vhd"), None);
        assert!(result.ok);
        assert_eq!(result.stem, "disk");
        assert_eq!(result.virtual_bytes, 1024 * 1024);
        assert_eq!(result.file_bytes, 1024 * 1024 + 512);
        assert_eq!(result.extension, "vhd");
    }

    #[test]
    fn blocks_fat32_folder_limit_and_free_space() {
        let big = form(ImageKind::Hard, "4 GiB", "big");
        let fat = volume(100 * 1024 * 1024 * 1024, "FAT32", 1, false);
        let blocked = validate_create(&big, Some(&fat));
        assert!(!blocked.ok);
        assert!(blocked.message.contains("FAT32"));

        let small = form(ImageKind::Flash, "8 MiB", "ok");
        let full = volume(1024 * 1024 * 1024, "NTFS", FOLDER_LIMIT, false);
        assert!(validate_create(&small, Some(&full)).message.contains("32"));

        let overwrite = volume(1024 * 1024 * 1024, "NTFS", FOLDER_LIMIT, true);
        assert!(validate_create(&small, Some(&overwrite)).ok);

        let tight = volume(1024, "ext4", 0, false);
        assert!(validate_create(&small, Some(&tight))
            .message
            .contains("free space"));
    }

    #[test]
    fn empty_name_disables_create_but_still_shows_bytes() {
        let result = validate_create(&form(ImageKind::Flash, "2 MiB", "  "), None);
        assert!(!result.ok);
        assert_eq!(result.message, "Enter a file name.");
        assert_eq!(result.virtual_bytes, 2 * 1024 * 1024);
    }
}
