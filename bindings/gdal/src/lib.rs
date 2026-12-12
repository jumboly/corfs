//! GDAL virtual file system `/vsicorfs/` for CORFS archives (`docs/gdal-vsi-plan.md`).
//!
//! `/vsicorfs/<archive>/<path inside>` opens a file inside an archive without
//! extracting it. A local archive is mapped (`corfs::Archive`); one behind another GDAL
//! file system (`/vsicurl/`, `/vsis3/`, …) is read with range reads through GDAL's own
//! VSI functions (`corfs::remote::RemoteArchive` over `source::VsiSource`).
//! The handler goes through GDAL's C plugin API (`VSIInstallPluginHandler`), not its
//! C++ classes, whose ABI changes between versions.
//!
//! All `unsafe` is at the C boundary in this file, `source.rs` and `ffi.rs`; every
//! callback catches panics, because unwinding into GDAL's C++ frames is undefined
//! behaviour.

mod ffi;
mod path;
mod registry;
mod source;

use corfs::remote::{RemoteArchive, RemoteFile, RemoteOptions};
use corfs::{Archive, Metadata};
use ffi::*;
use registry::{Registry, Stamp};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const PREFIX: &CStr = c"/vsicorfs/";

/// Oldest GDAL with everything this plugin needs: `VSIInstallPluginHandler`,
/// `VSIAllocFilesystemPluginCallbacksStruct`, and a `read_dir` that receives the
/// caller's limit all appeared in GDAL 3.0. Later fields (buffering 3.2, error/clear_err
/// 3.10) are set only when present. Only 3.12.3 has actually been tested.
const MIN_VERSION_NUM: i64 = 3_00_00_00;
/// `GDAL_COMPUTE_VERSION(3,2,0)`: `nBufferSize` / `nCacheSize` / `sibling_files`.
const V3_2: i64 = 3_02_00_00;
/// `GDAL_COMPUTE_VERSION(3,10,0)`: `error` / `clear_err`.
const V3_10: i64 = 3_10_00_00;

static REGISTRY: Registry = Registry::new(registry::CAPACITY);
static REGISTERED: OnceLock<bool> = OnceLock::new();

/// Entry point GDAL calls when it loads `gdal_corfs.<so|dylib|dll>` from
/// `GDAL_DRIVER_PATH` (the name is `GDALRegister_` + the file name after `gdal_`).
#[unsafe(no_mangle)]
pub extern "C" fn GDALRegister_corfs() {
    corfs_gdal_register();
}

/// Installs `/vsicorfs/` for applications that load the library themselves.
/// Returns 0 on success (also when already installed), non-zero if GDAL is too old or
/// installation failed (a `CPLError` says why). Safe to call more than once.
#[unsafe(no_mangle)]
pub extern "C" fn corfs_gdal_register() -> c_int {
    let ok = *REGISTERED.get_or_init(|| guard("register", false, register));
    if ok { 0 } else { 1 }
}

/// Number of times an archive file has been mapped and parsed. For tests and
/// diagnostics: opening many files of one archive should not raise it.
#[unsafe(no_mangle)]
pub extern "C" fn corfs_gdal_archive_open_count() -> usize {
    REGISTRY.opens()
}

fn register() -> bool {
    // SAFETY: GDALVersionInfo returns a pointer to a NUL-terminated string owned by
    // GDAL (thread-local buffer), valid until the next call on this thread.
    let version = unsafe {
        let p = GDALVersionInfo(c"VERSION_NUM".as_ptr());
        (!p.is_null())
            .then(|| CStr::from_ptr(p).to_str().ok()?.trim().parse::<i64>().ok())
            .flatten()
    };
    let Some(version) = version.filter(|&v| v >= MIN_VERSION_NUM) else {
        report(
            CPLE_NOT_SUPPORTED,
            &format!(
                "corfs-gdal: GDAL {} is too old; /vsicorfs/ needs GDAL 3.0 or later and was not registered",
                version.map_or("(unknown version)".into(), |v| v.to_string())
            ),
        );
        return false;
    };
    // SAFETY: the struct is allocated by the running GDAL with its own size and zeroed.
    // We write only fields that exist in that version (fields are appended, never moved;
    // see `PluginCallbacks`), through raw pointers so no reference to the possibly
    // longer Rust mirror is ever formed. GDAL copies the struct when installing it,
    // so freeing our copy afterwards is correct (cpl_vsil_plugin.cpp, 3.0 and 3.12).
    unsafe {
        let cb = VSIAllocFilesystemPluginCallbacksStruct();
        if cb.is_null() {
            report(CPLE_APP_DEFINED, "corfs-gdal: out of memory");
            return false;
        }
        (&raw mut (*cb).stat).write(Some(cb_stat));
        (&raw mut (*cb).read_dir).write(Some(cb_read_dir));
        (&raw mut (*cb).open).write(Some(cb_open));
        (&raw mut (*cb).tell).write(Some(cb_tell));
        (&raw mut (*cb).seek).write(Some(cb_seek));
        (&raw mut (*cb).read).write(Some(cb_read));
        // Its presence also tells drivers (GTiff) that batching their reads pays off
        // (`VSIHasOptimizedReadMultiRange`): a COG window then becomes one call here
        // instead of one read per tile. Measured over /vsicurl/ (README): a 300×200
        // window 7 → 5 requests and 511 → 347 KB; `gdalinfo -checksum` 6.2 → 4.8 MB.
        // Local archives get it too (it is per prefix); there it is a copy from the map.
        (&raw mut (*cb).read_multi_range).write(Some(cb_read_multi_range));
        (&raw mut (*cb).eof).write(Some(cb_eof));
        (&raw mut (*cb).close).write(Some(cb_close));
        // Not a write callback in effect: drivers flush read handles too (the
        // Shapefile driver on close), and without it GDAL reports an error each time.
        (&raw mut (*cb).flush).write(Some(cb_flush));
        if version >= V3_2 {
            // No GDAL-side buffering: reads are copies out of the mmap already, so a
            // cache would only add another copy. Zero is also what GDAL allocates;
            // written anyway so the decision is explicit.
            (&raw mut (*cb).n_buffer_size).write(0);
            (&raw mut (*cb).n_cache_size).write(0);
        }
        if version >= V3_10 {
            // Without these GDAL logs a debug line per call and ClearErr would not
            // reset our end-of-file flag.
            (&raw mut (*cb).error).write(Some(cb_error));
            (&raw mut (*cb).clear_err).write(Some(cb_clear_err));
        }
        let rc = VSIInstallPluginHandler(PREFIX.as_ptr(), cb);
        VSIFreeFilesystemPluginCallbacksStruct(cb);
        if rc != 0 {
            report(
                CPLE_APP_DEFINED,
                "corfs-gdal: VSIInstallPluginHandler failed",
            );
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------------
// Errors

/// Reports through GDAL's error handler, so it reaches the user however the host
/// shows errors (stderr for the CLI tools, the message log in QGIS).
fn report(err_no: c_int, msg: &str) {
    let msg = CString::new(msg.replace('\0', "?")).unwrap_or_default();
    // SAFETY: a constant "%s" format with one NUL-terminated string argument.
    unsafe { CPLError(CE_FAILURE, err_no, c"%s".as_ptr(), msg.as_ptr()) }
}

fn set_errno(e: c_int) {
    // SAFETY: the C library's thread-local errno location is always valid to write.
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = e
    }
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = e
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    let _ = e;
}

/// Runs a callback body so that a panic becomes an error return instead of unwinding
/// into GDAL.
fn guard<T>(what: &str, failed: T, f: impl FnOnce() -> T) -> T {
    // AssertUnwindSafe: on panic we only report and return `failed`; no state the
    // closure touched is used afterwards except the registry, whose lock recovers.
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        report(
            CPLE_APP_DEFINED,
            &format!("corfs-gdal: internal error (panic) in {what}"),
        );
        failed
    })
}

/// Why a path could not be resolved.
enum Fail {
    /// Nothing at that path. GDAL probes many paths that do not exist (sidecar files
    /// such as `.aux.xml`, `.qix`), so this is reported only when the caller asks.
    Missing(String),
    /// A real problem (corrupt archive, permission, unsupported path): always reported.
    Error(c_int, String),
}

impl Fail {
    fn report(&self, always: bool) {
        match self {
            Fail::Missing(m) if always => report(CPLE_OPEN_FAILED, m),
            Fail::Missing(_) => {}
            Fail::Error(n, m) => report(*n, m),
        }
    }

    fn errno(&self) -> c_int {
        match self {
            Fail::Missing(_) => libc::ENOENT,
            Fail::Error(..) => libc::EIO,
        }
    }
}

// ---------------------------------------------------------------------------------
// Path resolution

/// The archive and inner path named by a callback's file name (the part after
/// `/vsicorfs/`; GDAL strips the prefix before calling the plugin).
fn resolve(name: *const c_char) -> Result<(Arch, String, String), Fail> {
    if name.is_null() {
        return Err(Fail::Error(
            CPLE_APP_DEFINED,
            "/vsicorfs/: null file name".into(),
        ));
    }
    // SAFETY: GDAL passes a NUL-terminated string valid for the call; checked non-null.
    let name = unsafe { CStr::from_ptr(name) };
    let Ok(name) = name.to_str() else {
        return Err(Fail::Missing(format!(
            "/vsicorfs/{}: not UTF-8",
            name.to_string_lossy()
        )));
    };
    let full = format!("/vsicorfs/{name}");
    let Some(split) = path::split(name) else {
        return Err(Fail::Missing(format!(
            "{full}: no archive in the path (expected /vsicorfs/<file>.corfs/<path> or /vsicorfs/{{<archive>}}/<path>)"
        )));
    };
    let open_failed = |e: corfs::Error| match e {
        corfs::Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            Fail::Missing(format!("{full}: archive {}: {io}", split.archive))
        }
        corfs::Error::Io(io) => Fail::Error(
            CPLE_FILE_IO,
            format!("{full}: cannot open archive {}: {io}", split.archive),
        ),
        // Raised by the VSI source: the request failed, not the format.
        e @ corfs::Error::Remote(_) => Fail::Error(
            CPLE_FILE_IO,
            format!("{full}: cannot read archive {}: {e}", split.archive),
        ),
        e => Fail::Error(
            CPLE_OPEN_FAILED,
            format!(
                "{full}: {} is not a readable CORFS archive: {e}",
                split.archive
            ),
        ),
    };
    // Any `/vsi…/` path goes through GDAL, even `/vsimem/` or a local file spelled as
    // VSI path: GDAL knows how to read those, the mmap reader does not.
    let archive = if split.archive.starts_with("/vsi") {
        let stamp = vsi_stat(split.archive).map_err(|why| match why {
            None => Fail::Missing(format!(
                "{full}: archive {} not found (or not a file)",
                split.archive
            )),
            Some(why) => Fail::Error(
                CPLE_FILE_IO,
                format!("{full}: cannot stat archive {}: {why}", split.archive),
            ),
        })?;
        REGISTRY
            .get_remote(split.archive, stamp, || {
                let src = source::VsiSource::open(split.archive, stamp.len)?;
                RemoteArchive::open(src, RemoteOptions::default())
            })
            .map(Arch::Remote)
            .map_err(open_failed)?
    } else {
        REGISTRY
            .get(Path::new(split.archive))
            .map(Arch::Local)
            .map_err(open_failed)?
    };
    Ok((archive, full, split.inner.to_owned()))
}

/// Size and modification time of a regular file behind a VSI path, as GDAL knows them.
/// `/vsicurl/` and the cloud file systems answer from GDAL's own cache of object
/// properties once the object has been seen, so this costs no request on reuse (the
/// registry calls it on every lookup to notice a replaced object).
///
/// `Err(None)`: there is no such file. `Err(Some(why))`: GDAL could not tell, e.g. the
/// server answered 500 or 403; "no such file" would then send the user looking in the
/// wrong place.
fn vsi_stat(path: &str) -> Result<Stamp, Option<String>> {
    let c = CString::new(path).map_err(|_| None)?;
    // The VSI error state (`VSIError`) is GDAL's per-thread side channel for why a
    // stat failed, filled only with `VSI_STAT_SET_ERROR_FLAG`. GDAL turns a pending one
    // into the user-visible error when an open fails, so ours is read and the caller's
    // state put back as it was: the plugin must not change what the application sees.
    let last = || {
        // SAFETY: plain calls; the message is a NUL-terminated thread-local string.
        unsafe {
            let p = VSIGetLastErrorMsg();
            let msg = (!p.is_null()).then(|| CStr::from_ptr(p).to_owned());
            (VSIGetLastErrorNo(), msg.unwrap_or_default())
        }
    };
    let saved = last();
    // SAFETY: `struct stat` is plain data, valid when zeroed.
    let mut st: VsiStatBufL = unsafe { std::mem::zeroed() };
    // SAFETY: GDAL fills `st`; valid NUL-terminated name.
    let rc = unsafe {
        VSIErrorReset();
        let flags = VSI_STAT_NATURE_FLAG | VSI_STAT_SIZE_FLAG | VSI_STAT_SET_ERROR_FLAG;
        VSIStatExL(c.as_ptr(), &mut st, flags)
    };
    let (no, msg) = last();
    // SAFETY: restores the saved state; "%s" with one NUL-terminated argument.
    unsafe {
        if saved.0 == VSIE_NONE {
            VSIErrorReset();
        } else {
            VSIError(saved.0, c"%s".as_ptr(), saved.1.as_ptr());
        }
    }
    if rc != 0 {
        let msg = msg.to_string_lossy();
        // `/vsicurl/` reports a missing object as an HTTP error with the status in the
        // text; the cloud file systems as `VSIE_ObjectNotFound`.
        let missing = no == VSIE_NONE
            || no == VSIE_OBJECT_NOT_FOUND
            || msg.ends_with(" 404")
            || msg.ends_with(" 410");
        return Err((!missing).then(|| msg.into_owned()));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(None);
    }
    Ok(Stamp {
        len: u64::try_from(st.st_size).map_err(|_| None)?,
        // 0 = unknown (e.g. no Last-Modified header): then only the length can tell a
        // replaced object apart.
        mtime: u64::try_from(st.st_mtime)
            .ok()
            .filter(|&s| s > 0)
            .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
    })
}

/// A local (mapped) or remote archive; the callbacks treat both alike.
enum Arch {
    Local(Archive),
    Remote(RemoteArchive),
}

/// An open file of either kind of archive.
enum Data {
    Local(corfs::File),
    Remote(RemoteFile),
}

impl Arch {
    fn metadata(&self, inner: &str) -> corfs::Result<Option<Metadata>> {
        match self {
            Arch::Local(a) => a.metadata(inner),
            Arch::Remote(a) => a.metadata(inner),
        }
    }

    fn for_each_dir_entry<B>(
        &self,
        dir: &str,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> corfs::Result<ControlFlow<B>> {
        match self {
            Arch::Local(a) => a.for_each_dir_entry(dir, None, f),
            Arch::Remote(a) => a.for_each_dir_entry(dir, None, f),
        }
    }

    fn open_file(&self, inner: &str) -> corfs::Result<Option<Data>> {
        Ok(match self {
            Arch::Local(a) => a.open_file(inner)?.map(Data::Local),
            Arch::Remote(a) => a.open_file(inner)?.map(Data::Remote),
        })
    }
}

impl Data {
    fn len(&self) -> u64 {
        match self {
            Data::Local(f) => f.len(),
            Data::Remote(f) => f.len(),
        }
    }
}

/// Metadata of `inner`, with lookup errors classified like [`resolve`]'s.
fn lookup(archive: &Arch, full: &str, inner: &str) -> Result<Metadata, Fail> {
    match archive.metadata(inner) {
        Ok(Some(m)) => Ok(m),
        Ok(None) | Err(corfs::Error::Format(corfs::FormatError::InvalidPath(_))) => Err(
            Fail::Missing(format!("{full}: no such file or directory in the archive")),
        ),
        Err(e) => Err(Fail::Error(CPLE_FILE_IO, format!("{full}: {e}"))),
    }
}

// ---------------------------------------------------------------------------------
// File system callbacks

/// `VSIFilesystemPluginStatCallback` (cpl_vsi.h:563). GDAL has zeroed `buf`, so the
/// times stay 0 (the format stores none).
unsafe extern "C" fn cb_stat(
    _user: *mut c_void,
    name: *const c_char,
    buf: *mut VsiStatBufL,
    flags: c_int,
) -> c_int {
    guard("stat", -1, || {
        let r = resolve(name).and_then(|(a, full, inner)| lookup(&a, &full, &inner));
        match r {
            Ok(m) => {
                if buf.is_null() {
                    return -1;
                }
                let (mode, size) = match m {
                    Metadata::File { len } => (libc::S_IFREG | 0o444, len),
                    Metadata::Dir => (libc::S_IFDIR | 0o555, 0),
                };
                // SAFETY: GDAL passes a valid, writable VSIStatBufL (checked non-null).
                unsafe {
                    (*buf).st_mode = mode;
                    (*buf).st_size = i64::try_from(size).unwrap_or(i64::MAX);
                }
                0
            }
            Err(f) => {
                f.report(flags & VSI_STAT_SET_ERROR_FLAG != 0);
                set_errno(f.errno());
                -1
            }
        }
    })
}

/// `VSIFilesystemPluginReadDirCallback` (cpl_vsi.h:597). Returns names only (files,
/// then subdirectories), as a `CSLDestroy`-able list, or null if not a directory.
///
/// With `max_files > 0` at most `max_files + 1` names are returned: GDAL's own
/// handlers do the same, and callers such as `GDALOpenInfo::GetSiblingFiles` take
/// "more than `max_files`" as "listing truncated" and stop relying on it.
unsafe extern "C" fn cb_read_dir(
    _user: *mut c_void,
    name: *const c_char,
    max_files: c_int,
) -> *mut *mut c_char {
    guard("read_dir", std::ptr::null_mut(), || {
        let listed = resolve(name).and_then(|(a, full, inner)| {
            if lookup(&a, &full, &inner)? != Metadata::Dir {
                return Err(Fail::Missing(String::new()));
            }
            let limit = usize::try_from(max_files)
                .ok()
                .filter(|&n| n > 0)
                .map(|n| n.saturating_add(1));
            let mut names = Vec::new();
            let r = a.for_each_dir_entry(&inner, |n, _| {
                // Names never contain NUL (spec §6.1); skip rather than fail if one did.
                if let Ok(c) = CString::new(n) {
                    names.push(c);
                }
                if Some(names.len()) == limit {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            let _: ControlFlow<()> =
                r.map_err(|e| Fail::Error(CPLE_FILE_IO, format!("{full}: {e}")))?;
            Ok(names)
        });
        match listed {
            Ok(names) => to_csl(&names),
            Err(f) => {
                f.report(false);
                std::ptr::null_mut()
            }
        }
    })
}

/// A NULL-terminated string list in GDAL's allocator, so GDAL can `CSLDestroy` it.
fn to_csl(names: &[CString]) -> *mut *mut c_char {
    // SAFETY: VSICalloc returns zeroed memory for `len + 1` pointers or null; each slot
    // is filled with a VSIStrdup copy of a valid C string. On a failed copy the list is
    // still NULL-terminated at that slot, so CSLDestroy frees exactly what was copied.
    unsafe {
        let list = VSICalloc(names.len() + 1, size_of::<*mut c_char>()) as *mut *mut c_char;
        if list.is_null() {
            return list;
        }
        for (i, n) in names.iter().enumerate() {
            let s = VSIStrdup(n.as_ptr());
            if s.is_null() {
                CSLDestroy(list);
                return std::ptr::null_mut();
            }
            *list.add(i) = s;
        }
        list
    }
}

/// An open file: its own position and flags over the shared archive.
struct Handle {
    file: Data,
    pos: u64,
    eof: bool,
    /// A remote read failed (as `ferror`); cleared like `eof` by `clear_err`.
    error: bool,
}

/// `VSIFilesystemPluginOpenCallback` (cpl_vsi.h:617). Read modes only.
unsafe extern "C" fn cb_open(
    _user: *mut c_void,
    name: *const c_char,
    access: *const c_char,
) -> *mut c_void {
    guard("open", std::ptr::null_mut(), || {
        // SAFETY: GDAL passes a NUL-terminated mode string; null is checked.
        let access = (!access.is_null()).then(|| unsafe { CStr::from_ptr(access) }.to_bytes());
        let read_only = access.is_some_and(|m| {
            m.first() == Some(&b'r') && !m.iter().any(|c| matches!(c, b'w' | b'a' | b'+'))
        });
        if !read_only {
            // SAFETY: as in `resolve`; only used for the message.
            let shown = if name.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned()
            };
            report(
                CPLE_NOT_SUPPORTED,
                &format!(
                    "/vsicorfs/{shown}: CORFS archives are read-only (open mode \"{}\")",
                    String::from_utf8_lossy(access.unwrap_or_default())
                ),
            );
            set_errno(libc::EROFS);
            return std::ptr::null_mut();
        }
        let opened = resolve(name).and_then(|(a, full, inner)| match a.open_file(&inner) {
            Ok(Some(file)) => Ok(file),
            Ok(None) | Err(corfs::Error::Format(corfs::FormatError::InvalidPath(_))) => {
                Err(Fail::Missing(String::new()))
            }
            Err(e) => Err(Fail::Error(CPLE_FILE_IO, format!("{full}: {e}"))),
        });
        match opened {
            Ok(file) => Box::into_raw(Box::new(Handle {
                file,
                pos: 0,
                eof: false,
                error: false,
            }))
            .cast(),
            Err(f) => {
                f.report(false);
                set_errno(f.errno());
                std::ptr::null_mut()
            }
        }
    })
}

/// Borrows the handle behind a pointer GDAL got from `cb_open`.
///
/// SAFETY (for callers): `h` is null or a pointer returned by `cb_open` and not yet
/// passed to `cb_close`; GDAL does not use one handle from two threads at once.
unsafe fn handle<'a>(h: *mut c_void) -> Option<&'a mut Handle> {
    unsafe { h.cast::<Handle>().as_mut() }
}

/// `VSIFilesystemPluginTellCallback` (cpl_vsi.h:624)
unsafe extern "C" fn cb_tell(h: *mut c_void) -> VsiLOffset {
    // SAFETY: see `handle`.
    guard("tell", 0, || unsafe { handle(h) }.map_or(0, |h| h.pos))
}

/// `VSIFilesystemPluginSeekCallback` (cpl_vsi.h:629). Offsets are unsigned in VSI;
/// seeking past the end is allowed (reads there return 0) like GDAL's other handlers.
unsafe extern "C" fn cb_seek(h: *mut c_void, offset: VsiLOffset, whence: c_int) -> c_int {
    guard("seek", -1, || {
        // SAFETY: see `handle`.
        let Some(h) = (unsafe { handle(h) }) else {
            return -1;
        };
        let base = match whence {
            libc::SEEK_SET => 0,
            libc::SEEK_CUR => h.pos,
            libc::SEEK_END => h.file.len(),
            _ => {
                set_errno(libc::EINVAL);
                return -1;
            }
        };
        let Some(pos) = base.checked_add(offset) else {
            set_errno(libc::EINVAL);
            return -1;
        };
        h.pos = pos;
        h.eof = false;
        0
    })
}

/// `VSIFilesystemPluginReadCallback` (cpl_vsi.h:637). Returns whole elements read,
/// like `fread`; a short read sets end-of-file and still advances past the partial
/// element (what `/vsimem/` and the POSIX handler do).
unsafe extern "C" fn cb_read(h: *mut c_void, buf: *mut c_void, size: usize, count: usize) -> usize {
    guard("read", 0, || {
        // SAFETY: see `handle`.
        let Some(h) = (unsafe { handle(h) }) else {
            return 0;
        };
        if size == 0 || count == 0 {
            return 0;
        }
        let Some(want) = size.checked_mul(count) else {
            report(CPLE_APP_DEFINED, "/vsicorfs/: read size overflows");
            return 0;
        };
        if buf.is_null() {
            report(CPLE_APP_DEFINED, "/vsicorfs/: read into a null buffer");
            return 0;
        }
        let n = match &h.file {
            Data::Local(f) => {
                let bytes = f.as_bytes();
                let rest = usize::try_from(h.pos)
                    .ok()
                    .and_then(|p| bytes.get(p..))
                    .unwrap_or_default();
                let n = rest.len().min(want);
                // SAFETY: GDAL guarantees `buf` holds `size * count` bytes (checked above
                // not to overflow, and non-null); `n` is at most that, and the source is
                // our mapping, which cannot overlap a buffer GDAL owns.
                unsafe { std::ptr::copy_nonoverlapping(rest.as_ptr(), buf.cast::<u8>(), n) };
                n
            }
            Data::Remote(f) => {
                // SAFETY: as above, `buf` holds `want` bytes that GDAL owns and does not
                // touch during the call.
                let dst = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), want) };
                // `read_at` fills all it can: short only at the end of the file.
                match f.read_at(h.pos, dst) {
                    Ok(n) => n,
                    Err(e) => {
                        report(CPLE_FILE_IO, &format!("/vsicorfs/: {e}"));
                        h.error = true;
                        return 0;
                    }
                }
            }
        };
        h.pos += n as u64;
        if n < want {
            h.eof = true;
        }
        n / size
    })
}

/// Largest span one merged read of `cb_read_multi_range` covers (a range longer than
/// this is still read whole), bounding its temporary buffer; as `get_many` in `corfs`.
const MAX_MERGED_LEN: u64 = 16 << 20;

/// `VSIFilesystemPluginReadMultiRangeCallback` (cpl_vsi.h:644): fills `data[i]` with
/// `sizes[i]` bytes at `offsets[i]`; 0 on success, -1 if any range fails or lies beyond
/// the end. The position is left unchanged, as in GDAL's default implementation.
///
/// Remote: nearby ranges are merged (`corfs::remote::plan_ranges`, with the gap that
/// `get_many` uses) and each merged span is one `read_at`, so a COG window costs about
/// one request per run of neighbouring tiles rather than chunk-aligned reads per tile.
unsafe extern "C" fn cb_read_multi_range(
    h: *mut c_void,
    n: c_int,
    data: *mut *mut c_void,
    offsets: *const VsiLOffset,
    sizes: *const usize,
) -> c_int {
    guard("read_multi_range", -1, || {
        // SAFETY: see `handle`.
        let Some(h) = (unsafe { handle(h) }) else {
            return -1;
        };
        let Ok(n) = usize::try_from(n) else {
            return -1;
        };
        if n == 0 {
            return 0;
        }
        if data.is_null() || offsets.is_null() || sizes.is_null() {
            return -1;
        }
        // SAFETY: GDAL passes `n` entries in each array; checked non-null.
        let (data, offsets, sizes) = unsafe {
            (
                std::slice::from_raw_parts(data, n),
                std::slice::from_raw_parts(offsets, n),
                std::slice::from_raw_parts(sizes, n),
            )
        };
        if data.iter().zip(sizes).any(|(p, &s)| p.is_null() && s > 0) {
            return -1;
        }
        // Copies `src` into `data[i]`, which GDAL sized to `sizes[i]` bytes.
        let fill = |i: usize, src: &[u8]| {
            // SAFETY: `data[i]` is non-null (checked) and holds `sizes[i]` bytes; callers
            // pass exactly that many, from our own buffers.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), data[i].cast::<u8>(), src.len()) }
        };
        match &h.file {
            Data::Local(f) => {
                let bytes = f.as_bytes();
                for i in 0..n {
                    let r = usize::try_from(offsets[i])
                        .ok()
                        .and_then(|o| bytes.get(o..o.checked_add(sizes[i])?));
                    let Some(src) = r else { return -1 };
                    fill(i, src);
                }
                0
            }
            Data::Remote(f) => {
                let extents: Vec<corfs::Extent> = offsets
                    .iter()
                    .zip(sizes)
                    .map(|(&offset, &len)| corfs::Extent {
                        offset,
                        length: len as u64,
                        crc32c: 0,
                    })
                    .collect();
                let gap = RemoteOptions::default().merge_gap_bytes;
                let plan = match corfs::remote::plan_ranges(&extents, gap, MAX_MERGED_LEN) {
                    Ok(p) => p,
                    Err(_) => return -1,
                };
                for r in plan {
                    let Ok(len) = usize::try_from(r.len) else {
                        return -1;
                    };
                    let mut buf = vec![0u8; len];
                    match f.read_at(r.offset, &mut buf) {
                        Ok(got) if got == len => {}
                        // Short: a range reaches past the end of the file.
                        Ok(_) => return -1,
                        Err(e) => {
                            report(CPLE_FILE_IO, &format!("/vsicorfs/: {e}"));
                            h.error = true;
                            return -1;
                        }
                    }
                    for m in r.members {
                        // Inside `buf` by construction of the plan (each member lies
                        // whole within its range).
                        let start = (offsets[m] - r.offset) as usize;
                        fill(m, &buf[start..start + sizes[m]]);
                    }
                }
                0
            }
        }
    })
}

/// `VSIFilesystemPluginEofCallback` (cpl_vsi.h:657): set only by a read that hit the
/// end, cleared by seek (and `clear_err`), as with `feof`.
unsafe extern "C" fn cb_eof(h: *mut c_void) -> c_int {
    // SAFETY: see `handle`.
    guard("eof", 0, || {
        unsafe { handle(h) }.map_or(0, |h| c_int::from(h.eof))
    })
}

/// `VSIFilesystemPluginErrorCallback` (cpl_vsi.h:703). Only remote reads can fail;
/// reads from the mapping cannot, short of a crash (SIGBUS on a truncated file).
unsafe extern "C" fn cb_error(h: *mut c_void) -> c_int {
    // SAFETY: see `handle`.
    guard("error", 0, || {
        unsafe { handle(h) }.map_or(0, |h| c_int::from(h.error))
    })
}

/// `VSIFilesystemPluginClearErrCallback` (cpl_vsi.h:709)
unsafe extern "C" fn cb_clear_err(h: *mut c_void) {
    // SAFETY: see `handle`.
    guard("clear_err", (), || {
        if let Some(h) = unsafe { handle(h) } {
            h.eof = false;
            h.error = false;
        }
    })
}

/// `VSIFilesystemPluginFlushCallback` (cpl_vsi.h:669). Handles are read-only, so
/// there is never anything to flush; succeeding is what `fflush` does on a read stream.
unsafe extern "C" fn cb_flush(_h: *mut c_void) -> c_int {
    0
}

/// `VSIFilesystemPluginCloseCallback` (cpl_vsi.h:679)
unsafe extern "C" fn cb_close(h: *mut c_void) -> c_int {
    guard("close", -1, || {
        if h.is_null() {
            return -1;
        }
        // SAFETY: `h` came from `Box::into_raw` in `cb_open`, and GDAL closes it once.
        drop(unsafe { Box::from_raw(h.cast::<Handle>()) });
        0
    })
}
