//! Sequential reads of a decoded virtual disk.

use crate::core::error::Error;
use crate::core::limits::{CHUNK_BYTES, SECTOR_BYTES};
use crate::core::progress::Progress;
use crate::core::vhd::{VhdFooter, VHD_FOOTER_LEN};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) trait VirtualDisk {
    fn virtual_size(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error>;
}

pub(crate) fn read_exact_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(buf)
}

/// Stream a decoded virtual disk into `output`, then an optional fixed VHD footer.
pub(crate) fn write_decoded<F: FnMut(Progress) + ?Sized>(
    disk: &mut dyn VirtualDisk,
    output: &mut File,
    with_footer: bool,
    file_bytes: u64,
    cancel: &AtomicBool,
    progress: &mut F,
) -> Result<(), Error> {
    let virtual_size = disk.virtual_size();
    let footer = if with_footer {
        VHD_FOOTER_LEN as u64
    } else {
        0
    };
    if virtual_size.saturating_add(footer) != file_bytes {
        return Err(Error::invalid(
            "The output size does not match the decoded virtual disk.",
        ));
    }
    if !virtual_size.is_multiple_of(SECTOR_BYTES) {
        return Err(Error::invalid(
            "The virtual disk size is not a multiple of 512 bytes.",
        ));
    }
    let mut done = 0u64;
    let chunk = CHUNK_BYTES.min(usize::try_from(virtual_size.max(1)).unwrap_or(CHUNK_BYTES));
    let mut buf = vec![0u8; chunk];
    while done < virtual_size {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let n = usize::try_from(virtual_size - done)
            .unwrap_or(buf.len())
            .min(buf.len());
        disk.read_at(done, &mut buf[..n])?;
        output.write_all(&buf[..n])?;
        done += n as u64;
        progress(Progress::new(done, file_bytes, "Decoding image"));
    }
    if with_footer {
        output.write_all(&VhdFooter::fixed_now(virtual_size).to_bytes())?;
        progress(Progress::new(file_bytes, file_bytes, "Writing VHD footer"));
    }
    Ok(())
}
