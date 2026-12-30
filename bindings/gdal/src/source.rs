//! A `corfs` [`RangeSource`] backed by GDAL's own VSI functions, so an archive can sit
//! behind any GDAL file system (`/vsicurl/`, `/vsis3/`, `/vsiaz/`, `/vsimem/`, …) and
//! authentication, proxies, retries, config options and GDAL's HTTP cache all stay
//! GDAL's business. The plugin itself does no HTTP.

use crate::ffi::*;
use corfs::remote::{RangeSource, RemoteErrorKind};
use std::ffi::{CStr, CString, c_void};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Idle handles kept per archive: enough for the files a driver reads side by side
/// (a Shapefile reads `.shp`, `.shx` and `.dbf` in turn), few enough to be negligible.
const MAX_IDLE: usize = 4;

/// A read starting at most this far after where a handle's last read ended continues
/// that handle's stream. Not 0: GDAL's test for "sequential" is per 16 KiB download
/// chunk, not per byte, and formats skip small gaps (a COG has a few bytes of leader
/// and trailer around each tile). Kept small so separate inner files rarely match.
const CONTINUATION: u64 = 16 << 10;

/// The archive object, read through a small pool of `VSILFILE*` handles.
///
/// Why a pool and not one handle behind a lock: GDAL's `/vsicurl/` grows its download
/// size (doubling) while a *handle* reads sequentially. Through a single shared handle
/// the interleaved reads of several inner files (OGR alternates `.shp` and `.dbf`)
/// looked random to GDAL and the read-ahead never grew: `ogrinfo -al` on a 650 KB
/// Shapefile took 67 requests instead of 23 for the same files served plainly (18 with
/// this pool). So each read takes the idle handle whose previous read ended just
/// before it, keeping one sequential stream per handle as GDAL expects. A `VSILFILE*` must not be used by
/// two threads at once; a taken handle belongs to one read until returned, and no lock
/// is held during I/O, so threads reading different inner files do not wait for each
/// other. Opening another handle costs no request with `/vsicurl/`: the object's size
/// and the downloaded regions are cached by GDAL per process, not per handle.
pub struct VsiSource {
    path: CString,
    len: u64,
    /// Least recently returned first.
    idle: Mutex<Vec<Idle>>,
}

struct Idle {
    file: File,
    /// Where the handle's last read ended.
    next: u64,
}

struct File(*mut VsiLFile);

// SAFETY: a VSILFILE may be used from any thread as long as not concurrently; a `File`
// is owned by one read at a time (taken out of the pool, then returned).
unsafe impl Send for File {}

impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: opened by VSIFOpenL and closed only here.
        unsafe { VSIFCloseL(self.0) };
    }
}

impl VsiSource {
    /// Opens `path` for reading. `len` is the object's size as GDAL's stat reported it,
    /// which `Archive::open_remote` checks against the archive header.
    pub fn open(path: &str, len: u64) -> corfs::Result<VsiSource> {
        let path = CString::new(path).map_err(|_| remote_err(path, "path contains NUL"))?;
        let s = VsiSource {
            path,
            len,
            idle: Mutex::new(Vec::new()),
        };
        // Opened now so that a missing or unreadable object fails the archive open.
        let file = s.open_handle()?;
        s.lock().push(Idle { file, next: 0 });
        Ok(s)
    }

    fn name(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    fn open_handle(&self) -> corfs::Result<File> {
        let before = error_counter();
        // SAFETY: valid NUL-terminated strings.
        let fp = unsafe { VSIFOpenL(self.path.as_ptr(), c"rb".as_ptr()) };
        if fp.is_null() {
            return Err(gdal_err(&self.name(), "cannot open", before));
        }
        Ok(File(fp))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Idle>> {
        // Only whole handles are pushed and removed, so a panic elsewhere cannot leave
        // the list inconsistent.
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The idle handle this read continues (its last read ended at most
    /// [`CONTINUATION`] bytes before `offset`; the closest such); else a new handle
    /// (a new stream), unless the pool is full, when the least recently used is reused.
    fn take(&self, offset: u64) -> corfs::Result<File> {
        let found = {
            let mut idle = self.lock();
            let i = idle
                .iter()
                .enumerate()
                .filter(|(_, h)| h.next <= offset && offset - h.next <= CONTINUATION)
                .max_by_key(|(_, h)| h.next)
                .map(|(i, _)| i);
            match i {
                Some(i) => Some(idle.remove(i)),
                None if idle.len() >= MAX_IDLE => Some(idle.remove(0)),
                None => None,
            }
        };
        match found {
            Some(h) => Ok(h.file),
            None => self.open_handle(),
        }
    }

    fn give_back(&self, file: File, next: u64) {
        let mut idle = self.lock();
        idle.push(Idle { file, next });
        let evicted = (idle.len() > MAX_IDLE).then(|| idle.remove(0));
        // Closed after unlocking: closing is a call into GDAL like any other.
        drop(idle);
        drop(evicted);
    }

    /// Reads exactly `len` bytes at `offset` (the caller has bounded `len`).
    fn read_exact_at(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        let n = usize::try_from(len).map_err(|_| remote_err(&self.name(), "range too large"))?;
        let mut buf = vec![0u8; n];
        let file = self.take(offset)?;
        let before = error_counter();
        // SAFETY: `file` is an open handle owned by this call; `buf` holds `n` bytes.
        let got = unsafe {
            if VSIFSeekL(file.0, offset, libc::SEEK_SET) != 0 {
                return Err(gdal_err(
                    &self.name(),
                    &format!("cannot seek to {offset}"),
                    before,
                ));
            }
            VSIFReadL(buf.as_mut_ptr().cast::<c_void>(), 1, n, file.0)
        };
        if got != n {
            // The handle is dropped (closed), not returned: after a failed read it
            // may hold an error state.
            return Err(gdal_err(
                &self.name(),
                &format!("read {got} of {n} bytes at offset {offset}"),
                before,
            ));
        }
        self.give_back(file, offset + len);
        Ok(buf)
    }
}

impl RangeSource for VsiSource {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        self.read_exact_at(offset, len)
    }

    /// Short at the end of the object, by the length GDAL's stat gave: a read that
    /// ends earlier than that is a failure (e.g. a truncated transfer), not the answer.
    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        self.read_exact_at(0, max_len.min(self.len))
    }

    fn total_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

fn error_counter() -> u32 {
    // SAFETY: plain call into GDAL.
    unsafe { CPLGetErrorCounter() }
}

fn remote_err(path: &str, what: &str) -> corfs::Error {
    corfs::Error::Remote {
        // GDAL gives a message, not a cause that could be told apart reliably.
        kind: RemoteErrorKind::Other,
        message: format!("{path}: {what}"),
    }
}

/// An error carrying GDAL's last error message if the failed call emitted one (e.g.
/// the HTTP status from `/vsicurl/`), so the user sees why, not only that it failed.
fn gdal_err(path: &str, what: &str, counter_before: u32) -> corfs::Error {
    if error_counter() != counter_before {
        // SAFETY: GDAL returns a NUL-terminated thread-local string (never null).
        let msg = unsafe {
            let p = CPLGetLastErrorMsg();
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        if !msg.is_empty() {
            return remote_err(path, &format!("{what}: {msg}"));
        }
    }
    remote_err(path, what)
}
