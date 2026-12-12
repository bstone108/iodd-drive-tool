//! Minimal zip and tar.gz extractors for update packages.
//!
//! The release archives are deflate zip (macOS `ditto`) and gzip tar (Linux).
//! Both readers are pure Rust via `flate2` and `tar`, and they refuse paths
//! that would write outside the destination directory.

use flate2::read::{DeflateDecoder, GzDecoder};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub fn extract_zip(archive: &Path, dest_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dest_dir)?;
    let mut file = File::open(archive)?;
    let entries = read_central_directory(&mut file)?;
    for entry in entries {
        if entry.name.starts_with("__MACOSX/") || entry.name.contains("/__MACOSX/") {
            continue;
        }
        let out = safe_join(dest_dir, &entry.name)?;
        if entry.name.ends_with('/') || entry.name.ends_with('\\') {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        extract_entry(&mut file, &entry, &out)?;
        apply_mode(&out, entry.mode)?;
    }
    Ok(())
}

fn apply_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    if mode != 0 {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

pub fn extract_named_tar_gz(archive: &Path, file_name: &str, dest: &Path) -> io::Result<()> {
    let file = File::open(archive)?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        if path.file_name().and_then(|name| name.to_str()) != Some(file_name) {
            continue;
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut out = File::create(dest)?;
        io::copy(&mut entry, &mut out)?;
        out.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
        }
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("{file_name} was not in the archive"),
    ))
}

pub fn find_app_bundle(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: u32) -> Option<PathBuf> {
        if depth > 5 {
            return None;
        }
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("app")
                && path.join("Contents/MacOS/iodd-drive-tool").is_file()
            {
                return Some(path);
            }
            if path.is_dir() {
                if let Some(found) = walk(&path, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(root, 0)
}

struct ZipEntry {
    name: String,
    method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_offset: u64,
    mode: u32,
}

fn read_central_directory(file: &mut File) -> io::Result<Vec<ZipEntry>> {
    let len = file.metadata()?.len();
    if len < 22 {
        return Err(invalid("The zip file is truncated."));
    }
    let probe = len.min(22 + 65_535);
    file.seek(SeekFrom::End(-(probe as i64)))?;
    let mut tail = vec![0u8; probe as usize];
    file.read_exact(&mut tail)?;
    let eocd = tail
        .windows(22)
        .enumerate()
        .rev()
        .find(|(index, window)| {
            window[..4] == [0x50, 0x4b, 0x05, 0x06]
                && 22 + u16::from_le_bytes([window[20], window[21]]) as usize == tail.len() - index
        })
        .map(|(index, _)| index)
        .ok_or_else(|| invalid("The zip file has no end record."))?;
    let window = &tail[eocd..eocd + 22];
    let count = u16::from_le_bytes([window[10], window[11]]) as usize;
    let cd_size = u32::from_le_bytes(window[12..16].try_into().unwrap()) as u64;
    let cd_offset = u32::from_le_bytes(window[16..20].try_into().unwrap()) as u64;
    if cd_offset.saturating_add(cd_size) > len {
        return Err(invalid("The zip directory is out of range."));
    }
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut directory = vec![0u8; cd_size as usize];
    file.read_exact(&mut directory)?;
    let mut entries = Vec::with_capacity(count);
    let mut cursor = 0usize;
    while cursor + 46 <= directory.len() {
        if directory[cursor..cursor + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(invalid("The zip directory is damaged."));
        }
        let version_made =
            u16::from_le_bytes(directory[cursor + 4..cursor + 6].try_into().unwrap());
        let flags = u16::from_le_bytes(directory[cursor + 8..cursor + 10].try_into().unwrap());
        let method = u16::from_le_bytes(directory[cursor + 10..cursor + 12].try_into().unwrap());
        let compressed_size =
            u32::from_le_bytes(directory[cursor + 20..cursor + 24].try_into().unwrap()) as u64;
        let uncompressed_size =
            u32::from_le_bytes(directory[cursor + 24..cursor + 28].try_into().unwrap()) as u64;
        let name_len =
            u16::from_le_bytes(directory[cursor + 28..cursor + 30].try_into().unwrap()) as usize;
        let extra_len =
            u16::from_le_bytes(directory[cursor + 30..cursor + 32].try_into().unwrap()) as usize;
        let comment_len =
            u16::from_le_bytes(directory[cursor + 32..cursor + 34].try_into().unwrap()) as usize;
        let external = u32::from_le_bytes(directory[cursor + 38..cursor + 42].try_into().unwrap());
        let local_offset =
            u32::from_le_bytes(directory[cursor + 42..cursor + 46].try_into().unwrap()) as u64;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end > directory.len() {
            return Err(invalid("A zip name runs past the directory."));
        }
        if flags & 1 != 0 {
            return Err(invalid("Encrypted zip entries are not supported."));
        }
        if method != 0 && method != 8 {
            return Err(invalid(
                "Only stored and deflate zip entries are supported.",
            ));
        }
        let name = String::from_utf8_lossy(&directory[name_start..name_end]).into_owned();
        let mode = if version_made >> 8 == 3 {
            external >> 16
        } else {
            0
        };
        entries.push(ZipEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_offset,
            mode,
        });
        cursor = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn extract_entry(file: &mut File, entry: &ZipEntry, dest: &Path) -> io::Result<()> {
    file.seek(SeekFrom::Start(entry.local_offset))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if header[..4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err(invalid("A zip local header is missing."));
    }
    let name_len = u16::from_le_bytes([header[26], header[27]]) as u64;
    let extra_len = u16::from_le_bytes([header[28], header[29]]) as u64;
    file.seek(SeekFrom::Current((name_len + extra_len) as i64))?;
    let mut limited = Limited {
        inner: file,
        left: entry.compressed_size,
    };
    let mut out = File::create(dest)?;
    let written = match entry.method {
        0 => io::copy(&mut limited, &mut out)?,
        8 => {
            let mut decoder = DeflateDecoder::new(&mut limited);
            io::copy(&mut decoder, &mut out)?
        }
        _ => return Err(invalid("Unsupported zip compression.")),
    };
    if written != entry.uncompressed_size || limited.left != 0 {
        return Err(invalid("A zip entry decompressed to the wrong size."));
    }
    out.sync_all()?;
    Ok(())
}

fn safe_join(root: &Path, name: &str) -> io::Result<PathBuf> {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') || name.contains('\0') {
        return Err(invalid("The zip contains an unsafe path."));
    }
    let mut out = root.to_path_buf();
    let mut parts = 0usize;
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(invalid("The zip contains an unsafe path."));
        }
        out.push(part);
        parts += 1;
    }
    if parts == 0 {
        return Err(invalid("The zip contains an empty path."));
    }
    Ok(out)
}

struct Limited<'a, R> {
    inner: &'a mut R,
    left: u64,
}

impl<R: Read> Read for Limited<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let max = buf.len().min(self.left as usize);
        let read = self.inner.read(&mut buf[..max])?;
        self.left -= read as u64;
        Ok(read)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn push_u16(buf: &mut Vec<u8>, value: u16) {
        buf.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(buf: &mut Vec<u8>, value: u32) {
        buf.extend_from_slice(&value.to_le_bytes());
    }

    fn zip_entries(files: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut locals = Vec::new();
        let mut central = Vec::new();
        for (name, data, method) in files {
            let compressed = if *method == 8 {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            } else {
                data.to_vec()
            };
            let name_bytes = name.as_bytes();
            let offset = locals.len() as u32;
            push_u32(&mut locals, 0x0403_4b50);
            push_u16(&mut locals, 20);
            push_u16(&mut locals, 0);
            push_u16(&mut locals, *method);
            push_u16(&mut locals, 0);
            push_u16(&mut locals, 0);
            push_u32(&mut locals, crc32(data));
            push_u32(&mut locals, compressed.len() as u32);
            push_u32(&mut locals, data.len() as u32);
            push_u16(&mut locals, name_bytes.len() as u16);
            push_u16(&mut locals, 0);
            locals.extend_from_slice(name_bytes);
            locals.extend_from_slice(&compressed);

            push_u32(&mut central, 0x0201_4b50);
            push_u16(&mut central, 0x031e);
            push_u16(&mut central, 20);
            push_u16(&mut central, 0);
            push_u16(&mut central, *method);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, crc32(data));
            push_u32(&mut central, compressed.len() as u32);
            push_u32(&mut central, data.len() as u32);
            push_u16(&mut central, name_bytes.len() as u16);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, (0o100755u32) << 16);
            push_u32(&mut central, offset);
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = locals.len() as u32;
        let mut out = locals;
        out.extend_from_slice(&central);
        push_u32(&mut out, 0x0605_4b50);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, files.len() as u16);
        push_u16(&mut out, files.len() as u16);
        push_u32(&mut out, central.len() as u32);
        push_u32(&mut out, cd_offset);
        push_u16(&mut out, 0);
        out
    }

    #[test]
    fn zip_round_trip_keeps_store_and_deflate_and_rejects_traversal() {
        let payload = b"iodd-binary";
        let bytes = zip_entries(&[
            ("Demo.app/Contents/MacOS/iodd-drive-tool", payload, 0),
            ("Demo.app/Contents/Info.plist", b"plist", 8),
            ("../evil", b"nope", 0),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("app.zip");
        fs::write(&archive, &bytes).unwrap();
        let dest = dir.path().join("out");
        let err = extract_zip(&archive, &dest).unwrap_err();
        assert!(err.to_string().contains("unsafe"), "{err}");

        let bytes = zip_entries(&[
            ("Demo.app/Contents/MacOS/iodd-drive-tool", payload, 8),
            ("Demo.app/Contents/Info.plist", b"plist", 0),
        ]);
        fs::write(&archive, bytes).unwrap();
        extract_zip(&archive, &dest).unwrap();
        let app = find_app_bundle(&dest).unwrap();
        let binary = fs::read(app.join("Contents/MacOS/iodd-drive-tool")).unwrap();
        assert_eq!(binary, payload);
        assert_eq!(
            fs::read(dest.join("Demo.app/Contents/Info.plist")).unwrap(),
            b"plist"
        );
    }

    #[test]
    fn tar_gz_extracts_only_the_named_binary() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("tool.tar.gz");
        {
            let file = File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_path("iodd-drive-tool").unwrap();
            header.set_size(4);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append(&header, &b"new!"[..]).unwrap();
            let mut other = tar::Header::new_gnu();
            other.set_path("readme").unwrap();
            other.set_size(3);
            other.set_cksum();
            builder.append(&other, &b"doc"[..]).unwrap();
            builder.finish().unwrap();
        }
        let dest = dir.path().join("iodd-drive-tool");
        extract_named_tar_gz(&archive_path, "iodd-drive-tool", &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new!");
    }
}
