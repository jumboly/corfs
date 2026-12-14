//! C ABI for reading CORFS archives. The contract (ownership, lifetimes, threads,
//! errors) is documented in `include/corfs.h`, which is written by hand; the
//! functions here must match it, and `tests/header.rs` compiles and runs C and C++
//! programs against it to catch a mismatch.
//!
//! Every exported function runs inside `guard`, so a panic becomes
//! `CORFS_INTERNAL_ERROR` instead of unwinding into C. All `unsafe` is about the
//! caller's pointers and is kept to the small helpers below and the exported
//! functions' argument handling.

// The safety contract of each function is in include/corfs.h, which is what C callers
// read; repeating it in Rust doc comments would be a second copy to keep in step.
#![allow(clippy::missing_safety_doc)]
#![allow(non_camel_case_types)]

use corfs::remote::RemoteOptions;
use corfs::{Archive, File, Kind, Stat};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void};
use std::fmt::Display;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

pub type corfs_status = i32;

pub const CORFS_ABI_VERSION: u32 = 1;

pub const CORFS_OK: corfs_status = 0;
pub const CORFS_NOT_FOUND: corfs_status = 1;
pub const CORFS_INVALID_ARGUMENT: corfs_status = 2;
pub const CORFS_IO_ERROR: corfs_status = 3;
pub const CORFS_CORRUPT: corfs_status = 4;
pub const CORFS_UNSUPPORTED_VERSION: corfs_status = 5;
pub const CORFS_REMOTE_ERROR: corfs_status = 6;
pub const CORFS_UNSUPPORTED: corfs_status = 7;
pub const CORFS_INTERNAL_ERROR: corfs_status = 8;

pub const CORFS_KIND_NONE: i32 = 0;
pub const CORFS_KIND_FILE: i32 = 1;
pub const CORFS_KIND_DIR: i32 = 2;

pub const CORFS_LIST_FILES: i32 = 1;
pub const CORFS_LIST_DIRS: i32 = 2;
pub const CORFS_LIST_ALL: i32 = 3;

pub const CORFS_UNKNOWN: u64 = u64::MAX;

/// Entries fetched per refill of a [`CorfsDir`]. The listing is resumed after the last
/// entry for each batch (one root search and one block), so this bounds the memory of
/// a listing of any size while keeping that restart cost rare.
const DIR_BATCH: usize = 1024;

// ---- Errors -----------------------------------------------------------------------

thread_local! {
    /// NUL-terminated message of the last failure on this thread. A `Vec` rather than
    /// a `CString` so that clearing it (every "not found") does not allocate.
    static LAST_ERROR: RefCell<Vec<u8>> = RefCell::new(vec![0]);
}

fn set_last_error(msg: &str) {
    // `try_with`: during thread teardown the slot may be gone; the code still reports.
    let _ = LAST_ERROR.try_with(|e| {
        let mut e = e.borrow_mut();
        e.clear();
        // A NUL would cut the C string short; messages can quote caller input.
        e.extend(msg.bytes().map(|b| if b == 0 { b'?' } else { b }));
        e.push(0);
    });
}

/// A failure whose message is already recorded in `LAST_ERROR`.
struct Failed(corfs_status);

type Res<T> = Result<T, Failed>;

fn fail(code: corfs_status, msg: impl Display) -> Failed {
    set_last_error(&msg.to_string());
    Failed(code)
}

/// "Not found" is a normal answer (callers probe paths), so it gets no message.
fn not_found() -> Failed {
    set_last_error("");
    Failed(CORFS_NOT_FOUND)
}

fn invalid(msg: impl Display) -> Failed {
    fail(CORFS_INVALID_ARGUMENT, msg)
}

impl From<corfs::Error> for Failed {
    fn from(e: corfs::Error) -> Failed {
        fail(code_of(&e), &e)
    }
}

fn code_of(e: &corfs::Error) -> corfs_status {
    use corfs::{Error, FormatError as F};
    match e {
        Error::Io(io) => match io.kind() {
            std::io::ErrorKind::NotFound => CORFS_NOT_FOUND,
            std::io::ErrorKind::InvalidInput => CORFS_INVALID_ARGUMENT,
            _ => CORFS_IO_ERROR,
        },
        // `Corrupt` too: an archive of a collection, or a collection manifest, of a
        // version this library does not read.
        Error::Format(F::UnsupportedVersion(_) | F::UnsupportedFlags(_))
        | Error::Corrupt {
            cause: F::UnsupportedVersion(_) | F::UnsupportedFlags(_),
            ..
        } => CORFS_UNSUPPORTED_VERSION,
        // A path the caller gave breaks the path rules.
        Error::Format(F::InvalidPath(_)) => CORFS_INVALID_ARGUMENT,
        // A broken collection (bad manifest, missing or mismatched archive) is damaged
        // data, and must not read as CORFS_NOT_FOUND ("no such entry").
        Error::Format(_) | Error::Corrupt { .. } | Error::Collection(_) => CORFS_CORRUPT,
        Error::InvalidInput(_) => CORFS_INVALID_ARGUMENT,
        Error::Remote(_) => CORFS_REMOTE_ERROR,
        Error::Unsupported(_) => CORFS_UNSUPPORTED,
    }
}

/// Runs the body of an exported function: a panic becomes `CORFS_INTERNAL_ERROR`
/// instead of unwinding into C (which would abort the process at best).
fn guard(name: &str, f: impl FnOnce() -> Res<()>) -> corfs_status {
    // AssertUnwindSafe: after a panic we only report it. Handles touched by the body
    // hold no invariant that a half-finished call could break in a memory-unsafe way
    // (the archive is immutable; an iterator's buffer is merely incomplete).
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => CORFS_OK,
        Ok(Err(Failed(code))) => code,
        Err(_) => {
            fail(
                CORFS_INTERNAL_ERROR,
                format!("internal error (panic) in {name}"),
            )
            .0
        }
    }
}

// ---- Pointer helpers (the only places that trust the caller's pointers) ------------

/// SAFETY: `ptr` is NULL or points to `len` bytes readable for the duration of the call.
unsafe fn text<'a>(ptr: *const c_char, len: usize, what: &str) -> Res<&'a str> {
    if len == 0 {
        return Ok("");
    }
    if ptr.is_null() {
        return Err(invalid(format!("{what} is NULL with a non-zero length")));
    }
    if len > isize::MAX as usize {
        return Err(invalid(format!("{what} length is too large")));
    }
    // SAFETY: non-NULL, `len` readable bytes (caller's contract), `len <= isize::MAX`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    std::str::from_utf8(bytes).map_err(|_| invalid(format!("{what} is not UTF-8")))
}

/// SAFETY: `p` is NULL or a live handle returned by this library and not yet closed.
unsafe fn handle<'a, T>(p: *const T, what: &str) -> Res<&'a T> {
    // SAFETY: by the caller's contract a non-NULL `p` points to a live `T`.
    unsafe { p.as_ref() }.ok_or_else(|| invalid(format!("{what} is NULL")))
}

/// Writes `v` to an optional output.
/// SAFETY: `p` is NULL or valid for writing one `T` (alignment included).
unsafe fn put<T>(p: *mut T, v: T) {
    if !p.is_null() {
        // SAFETY: non-NULL and writable by the caller's contract. `write` does not
        // read or drop the old value, which may be uninitialised.
        unsafe { p.write(v) }
    }
}

/// Checks a required output pointer.
fn required<T>(p: *mut T, what: &str) -> Res<()> {
    if p.is_null() {
        return Err(invalid(format!("{what} is NULL")));
    }
    Ok(())
}

/// Hands a new handle to C. `out` was checked non-NULL.
/// SAFETY: `out` is valid for writing one pointer.
unsafe fn give<T>(out: *mut *mut T, v: T) {
    // SAFETY: by the caller's contract.
    unsafe { out.write(Box::into_raw(Box::new(v))) }
}

/// Drops a handle given out by [`give`].
/// SAFETY: `p` is NULL or came from `give` and is not used again.
unsafe fn take<T>(p: *mut T) {
    if !p.is_null() {
        // SAFETY: by the caller's contract `p` is an unaliased `Box<T>` pointer.
        drop(unsafe { Box::from_raw(p) });
    }
}

// ---- Handles -----------------------------------------------------------------------

// `corfs_archive` is a boxed `Archive` and `corfs_file` a boxed `File`. `Archive` is
// `Clone` (an `Arc`) and `Send + Sync`, which is what lets files and listings keep the
// archive alive and threads share the handle. A `File`'s position (`Read`/`Seek`) is
// not used: reads go through `read_at`-style access, so the handle can be shared
// between threads.

/// `corfs_dir`: pulls the push-style listing in batches of `DIR_BATCH`, resuming
/// after the last entry each time.
pub struct CorfsDir {
    archive: Archive,
    dir: String,
    /// `None` lists both kinds.
    kinds: Option<Kind>,
    /// The entry last returned (or the caller's `after`), NUL-terminated so that its
    /// name can be handed to C as is; the listing resumes after it.
    last: Option<(String, Kind)>,
    buf: VecDeque<(String, Stat)>,
    done: bool,
}

impl CorfsDir {
    fn refill(&mut self) -> Res<()> {
        let after = self
            .last
            .as_ref()
            .map(|(name, k)| (name.strip_suffix('\0').unwrap_or(name), *k));
        let buf = &mut self.buf;
        let flow = self.archive.list(&self.dir, self.kinds, after, |name, m| {
            let mut s = String::with_capacity(name.len() + 1);
            s.push_str(name);
            s.push('\0');
            buf.push_back((s, m));
            if buf.len() >= DIR_BATCH {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        self.done = flow.is_continue();
        Ok(())
    }
}

fn kind_of(s: Stat) -> (i32, u64) {
    match s {
        Stat::File(e) => (CORFS_KIND_FILE, e.length),
        Stat::Dir => (CORFS_KIND_DIR, 0),
    }
}

// ---- Exported functions ------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn corfs_abi_version() -> u32 {
    CORFS_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn corfs_last_error() -> *const c_char {
    // The buffer lives in a thread-local that is only rewritten by later calls on this
    // thread, which is exactly the validity the header promises.
    LAST_ERROR
        .try_with(|e| e.borrow().as_ptr().cast::<c_char>())
        .unwrap_or(c"".as_ptr())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_archive_open_mapped(
    path: *const c_char,
    path_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_archive_open_mapped", || {
        // SAFETY: the caller's contract, passed on.
        unsafe { open_path(path, path_len, out, Archive::open_mapped) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_archive_open_unmapped(
    path: *const c_char,
    path_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_archive_open_unmapped", || {
        // SAFETY: the caller's contract, passed on.
        unsafe { open_path(path, path_len, out, Archive::open_unmapped) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_archive_open_url(
    url: *const c_char,
    url_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_archive_open_url", || {
        required(out, "out")?;
        // SAFETY: `out` is non-NULL and, by the contract, writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: `url` points to `url_len` bytes (contract).
        let url = unsafe { text(url, url_len, "url") }?;
        let a = open_url(url)?;
        // SAFETY: checked above.
        unsafe { give(out, a) };
        Ok(())
    })
}

/// The body shared by the functions that open a local path: `out` is cleared first,
/// so a failure never leaves a stale handle behind.
/// SAFETY: as each caller's contract: `path` points to `path_len` bytes, `out` is NULL
/// or writable.
unsafe fn open_path(
    path: *const c_char,
    path_len: usize,
    out: *mut *mut Archive,
    open: impl FnOnce(&Path) -> corfs::Result<Archive>,
) -> Res<()> {
    required(out, "out")?;
    // SAFETY: `out` is non-NULL and, by the contract, writable.
    unsafe { out.write(std::ptr::null_mut()) };
    // SAFETY: `path` points to `path_len` bytes (contract).
    let path = unsafe { text(path, path_len, "path") }?;
    if path.is_empty() {
        return Err(invalid("path is empty"));
    }
    let a = open(Path::new(path))?;
    // SAFETY: checked above.
    unsafe { give(out, a) };
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_collection_open_mapped(
    path: *const c_char,
    path_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_collection_open_mapped", || {
        // SAFETY: the caller's contract, passed on.
        unsafe { open_path(path, path_len, out, Archive::open_collection_mapped) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_collection_open_unmapped(
    path: *const c_char,
    path_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_collection_open_unmapped", || {
        // SAFETY: the caller's contract, passed on.
        unsafe { open_path(path, path_len, out, Archive::open_collection_unmapped) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_collection_open_url(
    url: *const c_char,
    url_len: usize,
    out: *mut *mut Archive,
) -> corfs_status {
    guard("corfs_collection_open_url", || {
        required(out, "out")?;
        // SAFETY: `out` is non-NULL and, by the contract, writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: `url` points to `url_len` bytes (contract).
        let url = unsafe { text(url, url_len, "url") }?;
        let a = open_collection_url(url)?;
        // SAFETY: checked above.
        unsafe { give(out, a) };
        Ok(())
    })
}

#[cfg(feature = "http")]
fn open_collection_url(url: &str) -> Res<Archive> {
    Ok(Archive::open_collection_url(url)?)
}

#[cfg(not(feature = "http"))]
fn open_collection_url(_url: &str) -> Res<Archive> {
    Err(no_urls())
}

#[cfg(feature = "http")]
fn open_url(url: &str) -> Res<Archive> {
    use corfs::remote::HttpSource;
    Ok(Archive::open_remote(
        HttpSource::new(url)?,
        RemoteOptions::default(),
    )?)
}

#[cfg(not(feature = "http"))]
fn open_url(_url: &str) -> Res<Archive> {
    Err(no_urls())
}

#[cfg(not(feature = "http"))]
fn no_urls() -> Failed {
    fail(
        CORFS_UNSUPPORTED,
        "this library was built without URL support (cargo feature \"http\")",
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_archive_close(archive: *mut Archive) {
    // SAFETY: NULL or a handle from `corfs_archive_open*` or `corfs_collection_open*` closed only once (contract).
    guard("corfs_archive_close", || {
        unsafe { take(archive) };
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_archive_info(
    archive: *const Archive,
    file_count: *mut u64,
    archive_size: *mut u64,
    case_insensitive: *mut i32,
) -> corfs_status {
    guard("corfs_archive_info", || {
        // SAFETY: NULL or a live handle (contract).
        let a = unsafe { handle(archive, "archive") }?;
        let h = a.header();
        // SAFETY: each output is NULL or writable (contract).
        unsafe {
            put(file_count, h.map_or(CORFS_UNKNOWN, |h| h.file_count));
            put(archive_size, h.map_or(CORFS_UNKNOWN, |h| h.archive_length));
            put(case_insensitive, i32::from(a.is_case_insensitive()));
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_stat(
    archive: *const Archive,
    path: *const c_char,
    path_len: usize,
    kind: *mut i32,
    size: *mut u64,
) -> corfs_status {
    guard("corfs_stat", || {
        // SAFETY: NULL or a live handle; `path` points to `path_len` bytes (contract).
        let a = unsafe { handle(archive, "archive") }?;
        let path = unsafe { text(path, path_len, "path") }?;
        let (k, n) = kind_of(a.stat(path)?.ok_or_else(not_found)?);
        // SAFETY: each output is NULL or writable (contract).
        unsafe {
            put(kind, k);
            put(size, n);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_file_open(
    archive: *const Archive,
    path: *const c_char,
    path_len: usize,
    out: *mut *mut File,
) -> corfs_status {
    guard("corfs_file_open", || {
        required(out, "out")?;
        // SAFETY: `out` is non-NULL and, by the contract, writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: NULL or a live handle; `path` points to `path_len` bytes (contract).
        let a = unsafe { handle(archive, "archive") }?;
        let path = unsafe { text(path, path_len, "path") }?;
        let f = a.open_file(path)?.ok_or_else(not_found)?;
        // SAFETY: checked above.
        unsafe { give(out, f) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_file_close(file: *mut File) {
    // SAFETY: NULL or a handle from `corfs_file_open` closed only once (contract).
    guard("corfs_file_close", || {
        unsafe { take(file) };
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_file_size(file: *const File, size: *mut u64) -> corfs_status {
    guard("corfs_file_size", || {
        required(size, "size")?;
        // SAFETY: NULL or a live handle; `size` is non-NULL and writable (contract).
        let f = unsafe { handle(file, "file") }?;
        unsafe { put(size, f.len()) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_file_read_at(
    file: *const File,
    offset: u64,
    buf: *mut c_void,
    buf_len: usize,
    n_read: *mut usize,
) -> corfs_status {
    guard("corfs_file_read_at", || {
        required(n_read, "n_read")?;
        // SAFETY: `n_read` is non-NULL and writable (contract). Zero first, so that a
        // failure never leaves a stale count behind.
        unsafe { n_read.write(0) };
        // SAFETY: NULL or a live handle (contract).
        let f = unsafe { handle(file, "file") }?;
        if buf.is_null() && buf_len > 0 {
            return Err(invalid("buf is NULL with a non-zero length"));
        }
        if buf_len > isize::MAX as usize {
            return Err(invalid("buf_len is too large"));
        }
        // Bytes to copy: the rest of the file, at most `buf_len`. Fits `usize`.
        let n = f.len().saturating_sub(offset).min(buf_len as u64) as usize;
        if n == 0 {
            return Ok(());
        }
        let dst = buf.cast::<u8>();
        match f.as_bytes() {
            Some(bytes) => {
                // `offset < len` here, and the file's bytes are in memory.
                let src = usize::try_from(offset)
                    .ok()
                    .and_then(|o| bytes.get(o..o.checked_add(n)?))
                    .ok_or_else(|| fail(CORFS_INTERNAL_ERROR, "read range out of bounds"))?;
                // SAFETY: `dst` is writable for `buf_len >= n` bytes (contract) and cannot
                // overlap the read-only mapping `src` lies in.
                unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, n) };
            }
            None => {
                // SAFETY: `dst` is writable for `buf_len >= n` bytes (contract). Zeroed
                // first because a `&mut [u8]` must not cover uninitialised memory.
                let dst = unsafe {
                    std::ptr::write_bytes(dst, 0, n);
                    std::slice::from_raw_parts_mut(dst, n)
                };
                let got = f.read_at(offset, dst)?;
                if got != n {
                    return Err(fail(CORFS_INTERNAL_ERROR, "short remote read"));
                }
            }
        }
        // SAFETY: as above.
        unsafe { n_read.write(n) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_file_data(
    file: *const File,
    data: *mut *const u8,
    len: *mut usize,
) -> corfs_status {
    guard("corfs_file_data", || {
        required(data, "data")?;
        required(len, "len")?;
        // SAFETY: NULL or a live handle (contract).
        let f = unsafe { handle(file, "file") }?;
        // The slice is in the mapping, which the file handle keeps alive through its
        // `Archive` clone; that is the lifetime the header promises.
        let Some(bytes) = f.as_bytes() else {
            return Err(fail(
                CORFS_UNSUPPORTED,
                "zero-copy access needs a memory-mapped archive (corfs_archive_open_mapped); use corfs_file_read_at",
            ));
        };
        // SAFETY: both outputs are non-NULL and writable (contract).
        unsafe {
            data.write(bytes.as_ptr());
            len.write(bytes.len());
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_dir_open(
    archive: *const Archive,
    dir: *const c_char,
    dir_len: usize,
    kinds: i32,
    after: *const c_char,
    after_len: usize,
    after_kind: i32,
    out: *mut *mut CorfsDir,
) -> corfs_status {
    guard("corfs_dir_open", || {
        required(out, "out")?;
        // SAFETY: `out` is non-NULL and, by the contract, writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: NULL or a live handle; strings point to their lengths (contract).
        let a = unsafe { handle(archive, "archive") }?;
        let dir = unsafe { text(dir, dir_len, "dir") }?;
        let kinds = match kinds {
            CORFS_LIST_FILES => Some(Kind::File),
            CORFS_LIST_DIRS => Some(Kind::Dir),
            CORFS_LIST_ALL => None,
            k => return Err(invalid(format!("kinds {k} is not a CORFS_LIST_* value"))),
        };
        let after_kind = match after_kind {
            CORFS_KIND_NONE => None,
            CORFS_KIND_FILE => Some(Kind::File),
            CORFS_KIND_DIR => Some(Kind::Dir),
            k => {
                return Err(invalid(format!(
                    "after_kind {k} is not a CORFS_KIND_* value"
                )));
            }
        };
        let last = match after_kind {
            None => None,
            Some(m) => {
                // SAFETY: `after` points to `after_len` bytes (contract).
                let name = unsafe { text(after, after_len, "after") }?;
                Some((format!("{name}\0"), m))
            }
        };
        // The core lists a missing directory as empty; a caller enumerating a path
        // that is not there (or is a file) should hear so, as from an OS.
        if a.stat(dir)? != Some(Stat::Dir) {
            return Err(not_found());
        }
        let it = CorfsDir {
            archive: a.clone(),
            dir: dir.to_owned(),
            kinds,
            last,
            buf: VecDeque::new(),
            done: false,
        };
        // SAFETY: checked above.
        unsafe { give(out, it) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_dir_next(
    dir: *mut CorfsDir,
    kind: *mut i32,
    name: *mut *const c_char,
    name_len: *mut usize,
    size: *mut u64,
) -> corfs_status {
    guard("corfs_dir_next", || {
        required(kind, "kind")?;
        // SAFETY: NULL or a live handle used by this thread alone (contract).
        let it = unsafe { dir.as_mut() }.ok_or_else(|| invalid("dir is NULL"))?;
        if it.buf.is_empty() && !it.done {
            it.refill()?;
        }
        let next = it.buf.pop_front();
        let (k, n) = next
            .as_ref()
            .map_or((CORFS_KIND_NONE, 0), |(_, m)| kind_of(*m));
        it.last = next.map(|(s, m)| (s, m.kind()));
        let (ptr, len) = match &it.last {
            Some((s, _)) => (s.as_ptr().cast::<c_char>(), s.len() - 1),
            None => (std::ptr::null(), 0),
        };
        // SAFETY: `kind` is non-NULL; every output is NULL or writable (contract). The
        // name lives in `it.last` until the next call on this iterator.
        unsafe {
            put(kind, k);
            put(name, ptr);
            put(name_len, len);
            put(size, n);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn corfs_dir_close(dir: *mut CorfsDir) {
    // SAFETY: NULL or a handle from `corfs_dir_open` closed only once (contract).
    guard("corfs_dir_close", || {
        unsafe { take(dir) };
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    /// No exported function can be made to panic from outside, so the guard itself is
    /// tested: the panic stops here and becomes a code and a message.
    #[test]
    fn panic_becomes_internal_error() {
        let st = guard("corfs_test", || panic!("boom"));
        assert_eq!(st, CORFS_INTERNAL_ERROR);
        let msg = unsafe { CStr::from_ptr(corfs_last_error()) };
        assert_eq!(
            msg.to_str().unwrap(),
            "internal error (panic) in corfs_test"
        );
    }

    #[test]
    fn messages_never_contain_nul() {
        set_last_error("a\0b");
        let msg = unsafe { CStr::from_ptr(corfs_last_error()) };
        assert_eq!(msg.to_bytes(), b"a?b");
    }
}
