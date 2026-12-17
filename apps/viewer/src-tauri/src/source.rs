//! The viewer's two needs on top of `corfs::Archive` that the library leaves to it:
//! refusing whole-archive scans on a remote archive up front, and reading a bounded
//! range of a file.
//!
//! What needs a full scan (verify, extract, search) has no remote counterpart in the
//! library: [`local`] refuses a remote archive with `NotForRemote` before a job starts,
//! instead of the job failing on the library's `Unsupported`.

use crate::error::{AppError, AppResult, ErrorKind};
use corfs::{Archive, File};

/// `a` if it is local, for the operations that scan it whole.
pub fn local(a: &Archive) -> AppResult<&Archive> {
    if a.is_mapped() {
        Ok(a)
    } else {
        Err(AppError::new(
            ErrorKind::NotForRemote,
            "not available for a remote archive (it would read the whole archive)",
        ))
    }
}

/// `len` bytes of `f` from `start` (fewer at the end of the file; none past it). A
/// remote file makes one request for exactly that range, so the caller bounds `len`.
/// Not CRC-checked: a range cannot be (the CRC covers the whole file).
pub fn read(f: &File, start: u64, len: u64) -> AppResult<Vec<u8>> {
    let end = start.saturating_add(len).min(f.len());
    if start >= end {
        return Ok(Vec::new());
    }
    let n = usize::try_from(end - start)
        .map_err(|_| AppError::new(ErrorKind::Io, "range too large"))?;
    let mut buf = vec![0u8; n];
    let got = f.read_at(start, &mut buf)?;
    buf.truncate(got);
    Ok(buf)
}
