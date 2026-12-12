//! Convert-tab destination folder state.
//!
//! The destination starts as the source file's folder. Typing, pasting, or
//! browsing a different folder keeps that choice when the source path changes.
//! Clearing the source forgets the override.

use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConvertFormState {
    source: String,
    folder_overridden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceUpdate {
    /// `Some` replaces the destination folder. `None` leaves a user override.
    pub folder: Option<String>,
    pub stem: String,
}

impl ConvertFormState {
    pub(crate) fn new() -> Self {
        Self {
            source: String::new(),
            folder_overridden: false,
        }
    }

    pub(crate) fn source_changed(&mut self, source: &str) -> Option<SourceUpdate> {
        if self.source == source {
            return None;
        }
        self.source = source.to_string();
        if source.is_empty() {
            self.folder_overridden = false;
            return Some(SourceUpdate {
                folder: Some(String::new()),
                stem: String::new(),
            });
        }
        let stem = Path::new(source)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let folder = if self.folder_overridden {
            None
        } else {
            Some(parent_folder(source))
        };
        Some(SourceUpdate { folder, stem })
    }

    pub(crate) fn set_folder_overridden(&mut self) {
        self.folder_overridden = true;
    }
}

pub(crate) fn parent_folder(source: &str) -> String {
    match Path::new(source).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_folder_tracks_the_source_until_the_user_overrides_it() {
        let mut form = ConvertFormState::new();
        let first = form
            .source_changed("/images/source/disk.img")
            .expect("source changed");
        assert_eq!(first.folder.as_deref(), Some("/images/source"));
        assert_eq!(first.stem, "disk");
        assert!(form.source_changed("/images/source/disk.img").is_none());

        form.set_folder_overridden();
        let next = form
            .source_changed("/other/drive.qcow2")
            .expect("source changed");
        assert_eq!(next.folder, None);
        assert_eq!(next.stem, "drive");

        let cleared = form.source_changed("").expect("cleared");
        assert_eq!(cleared.folder.as_deref(), Some(""));
        assert_eq!(cleared.stem, "");

        let again = form.source_changed("/fresh/photo.img").expect("new source");
        assert_eq!(again.folder.as_deref(), Some("/fresh"));
        assert_eq!(again.stem, "photo");
    }

    #[test]
    fn a_bare_file_name_has_no_destination_folder() {
        let mut form = ConvertFormState::new();
        let update = form.source_changed("disk.img").expect("source");
        assert_eq!(update.folder.as_deref(), Some(""));
        assert_eq!(update.stem, "disk");
    }
}
