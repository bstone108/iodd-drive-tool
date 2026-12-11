use crate::core::error::Error;
use crate::core::limits::CHUNK_BYTES;
use crate::core::progress::Progress;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn write_zeros<W: Write, F: FnMut(Progress) + ?Sized>(
    writer: &mut W,
    bytes: u64,
    bytes_done_base: u64,
    bytes_total: u64,
    phase: &str,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let zeros = vec![0u8; CHUNK_BYTES.min(bytes.max(1) as usize)];
    write_repeated(
        writer,
        bytes,
        &zeros,
        bytes_done_base,
        bytes_total,
        phase,
        cancel,
        progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_repeated<W: Write, F: FnMut(Progress) + ?Sized>(
    writer: &mut W,
    bytes: u64,
    pattern: &[u8],
    bytes_done_base: u64,
    bytes_total: u64,
    phase: &str,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let mut remaining = bytes;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let take = usize::try_from(remaining)
            .unwrap_or(pattern.len())
            .min(pattern.len());
        writer.write_all(&pattern[..take])?;
        remaining -= take as u64;
        progress(Progress::new(
            bytes_done_base + (bytes - remaining),
            bytes_total,
            phase,
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn copy_bytes<R: Read, W: Write, F: FnMut(Progress) + ?Sized>(
    reader: &mut R,
    writer: &mut W,
    bytes: u64,
    bytes_done_base: u64,
    bytes_total: u64,
    phase: &str,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let mut buffer = vec![0u8; CHUNK_BYTES.min(bytes.max(1) as usize)];
    let mut remaining = bytes;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let take = usize::try_from(remaining)
            .unwrap_or(buffer.len())
            .min(buffer.len());
        reader.read_exact(&mut buffer[..take])?;
        writer.write_all(&buffer[..take])?;
        remaining -= take as u64;
        progress(Progress::new(
            bytes_done_base + (bytes - remaining),
            bytes_total,
            phase,
        ));
    }
    Ok(())
}

pub fn files_identical(left: &Path, right: &Path) -> Result<bool, Error> {
    let mut a = File::open(left)?;
    let mut b = File::open(right)?;
    let len_a = a.metadata()?.len();
    let len_b = b.metadata()?.len();
    if len_a != len_b {
        return Ok(false);
    }
    let mut buf_a = vec![0u8; CHUNK_BYTES];
    let mut buf_b = vec![0u8; CHUNK_BYTES];
    let mut remaining = len_a;
    while remaining > 0 {
        let take = usize::try_from(remaining)
            .unwrap_or(CHUNK_BYTES)
            .min(CHUNK_BYTES);
        a.read_exact(&mut buf_a[..take])?;
        b.read_exact(&mut buf_b[..take])?;
        if buf_a[..take] != buf_b[..take] {
            return Ok(false);
        }
        remaining -= take as u64;
    }
    Ok(true)
}

pub fn file_prefix_equals(path: &Path, expected: &[u8]) -> Result<bool, Error> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; expected.len()];
    file.read_exact(&mut buf)?;
    Ok(buf == expected)
}

pub fn read_at(file: &mut File, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn zero_fill_can_be_cancelled() {
        let mut cursor = Cursor::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let mut calls = 0u32;
        let err = write_zeros(
            &mut cursor,
            (CHUNK_BYTES as u64) * 3,
            0,
            (CHUNK_BYTES as u64) * 3,
            "Writing zeros",
            &cancel,
            &mut |_| {
                calls += 1;
                cancel.store(true, Ordering::Relaxed);
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled));
        assert_eq!(calls, 1);
        assert_eq!(cursor.get_ref().len(), CHUNK_BYTES);
    }

    #[test]
    fn copy_preserves_bytes() {
        let source = b"abcdefghijklmnopqrstuvwxyz".to_vec();
        let mut reader = Cursor::new(source.clone());
        let mut writer = Cursor::new(Vec::new());
        let cancel = AtomicBool::new(false);
        copy_bytes(
            &mut reader,
            &mut writer,
            source.len() as u64,
            0,
            source.len() as u64,
            "Copy",
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(writer.into_inner(), source);
    }
}
