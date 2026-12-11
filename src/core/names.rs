/// Check a file stem before an extension is appended.
pub fn validate_stem(stem: &str) -> Result<&str, String> {
    let stem = stem.trim();
    if stem.is_empty() {
        return Err("Enter a file name.".to_string());
    }
    if stem.len() > 200 {
        return Err("File name is too long.".to_string());
    }
    let invalid = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
    if stem.contains(invalid) || stem.chars().any(|ch| ch.is_control()) {
        return Err("File name contains invalid characters.".to_string());
    }
    if stem.ends_with([' ', '.']) {
        return Err("File name cannot end with a space or a period.".to_string());
    }
    let upper = stem.to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&upper.as_str()) {
        return Err("That file name is reserved on Windows.".to_string());
    }
    Ok(stem)
}

/// Drop a trailing image extension the user typed into the stem field.
pub fn normalize_stem(stem: &str) -> String {
    let trimmed = stem.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [".rmd", ".vhd", ".ima", ".dsk", ".img", ".bin"] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            let end = trimmed.len() - suffix.len();
            if stripped.is_empty() {
                return String::new();
            }
            return trimmed[..end].trim().to_string();
        }
    }
    trimmed.to_string()
}

pub fn file_name(stem: &str, extension: &str) -> String {
    format!("{stem}.{extension}")
}

pub fn extension_of(path: &std::path::Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_reserved_names() {
        assert!(validate_stem("  ").is_err());
        assert!(validate_stem("CON").is_err());
        assert!(validate_stem("com1").is_err());
        assert!(validate_stem("disk/name").is_err());
        assert!(validate_stem("disk.").is_err());
        assert_eq!(validate_stem(" VirtualDrive ").unwrap(), "VirtualDrive");
    }

    #[test]
    fn strips_a_typed_extension() {
        assert_eq!(normalize_stem("disk.VHD"), "disk");
        assert_eq!(normalize_stem("my.disk"), "my.disk");
        assert_eq!(normalize_stem(".vhd"), "");
    }
}
