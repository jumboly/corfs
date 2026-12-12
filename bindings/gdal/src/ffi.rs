//! The few GDAL C items this plugin uses, declared by hand (no `gdal-sys`/bindgen:
//! a generated binding pins one GDAL version's headers, and we need a dozen items).
//! Line numbers refer to the headers of GDAL 3.12.3.
//!
//! The symbols are resolved from the libgdal already loaded in the host process
//! (see `build.rs`), never from a copy linked into the plugin.

use std::ffi::{c_char, c_int, c_void};

/// `typedef GUIntBig vsi_l_offset;` (cpl_vsi.h:136)
pub type VsiLOffset = u64;

/// `VSIStatBufL` is `struct VSI_STAT64_T` (cpl_vsi.h:192), which is `struct stat` on
/// macOS (cpl_config.h:47) and a layout-identical `stat64` on 64-bit Linux.
pub type VsiStatBufL = libc::stat;

/// `CE_Failure = 3` (cpl_error.h:41)
pub const CE_FAILURE: c_int = 3;
/// `#define CPLE_AppDefined 1` (cpl_error.h:85)
pub const CPLE_APP_DEFINED: c_int = 1;
/// `#define CPLE_FileIO 3` (cpl_error.h:89)
pub const CPLE_FILE_IO: c_int = 3;
/// `#define CPLE_OpenFailed 4` (cpl_error.h:91)
pub const CPLE_OPEN_FAILED: c_int = 4;
/// `#define CPLE_NotSupported 6` (cpl_error.h:95)
pub const CPLE_NOT_SUPPORTED: c_int = 6;
/// `#define VSI_STAT_SET_ERROR_FLAG 0x8` (cpl_vsi.h:207)
pub const VSI_STAT_SET_ERROR_FLAG: c_int = 0x8;

pub type StatCb =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut VsiStatBufL, c_int) -> c_int;
pub type ReadDirCb = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *mut *mut c_char;
pub type OpenCb = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *mut c_void;
pub type TellCb = unsafe extern "C" fn(*mut c_void) -> VsiLOffset;
pub type SeekCb = unsafe extern "C" fn(*mut c_void, VsiLOffset, c_int) -> c_int;
pub type ReadCb = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, usize) -> usize;
pub type EofCb = unsafe extern "C" fn(*mut c_void) -> c_int;
pub type FlushCb = unsafe extern "C" fn(*mut c_void) -> c_int;
pub type CloseCb = unsafe extern "C" fn(*mut c_void) -> c_int;
pub type ErrorCb = unsafe extern "C" fn(*mut c_void) -> c_int;
pub type ClearErrCb = unsafe extern "C" fn(*mut c_void);

/// Unused callback slots: only their size (one function pointer) matters.
type Unused = *mut c_void;

/// `VSIFilesystemPluginCallbacksStruct` (cpl_vsi.h:718-765), up to the last field this
/// plugin writes (`clear_err`, which is also the last one in 3.12).
///
/// GDAL only ever appends fields (cpl_vsi.h:759-764), so the offset of each field is
/// the same in every version that has it. The struct is never built in Rust: GDAL
/// allocates it (`VSIAllocFilesystemPluginCallbacksStruct`, sized for the running
/// GDAL) and copies `sizeof` of its own definition in `VSIInstallPluginHandler`.
/// We write a field only if the running GDAL has it (see `register` in lib.rs), so a
/// write never goes past the allocation even when it is shorter than this mirror.
/// Fields newer than `clear_err` are left as GDAL zeroed them (= not implemented).
#[repr(C)]
pub struct PluginCallbacks {
    // ---- GDAL 3.0 ----
    pub p_user_data: *mut c_void,
    pub stat: Option<StatCb>,
    unlink: Unused,
    rename: Unused,
    mkdir: Unused,
    rmdir: Unused,
    pub read_dir: Option<ReadDirCb>,
    pub open: Option<OpenCb>,
    pub tell: Option<TellCb>,
    pub seek: Option<SeekCb>,
    pub read: Option<ReadCb>,
    read_multi_range: Unused,
    get_range_status: Unused,
    pub eof: Option<EofCb>,
    write: Unused,
    pub flush: Option<FlushCb>,
    truncate: Unused,
    pub close: Option<CloseCb>,
    // ---- GDAL 3.2 ----
    pub n_buffer_size: usize,
    pub n_cache_size: usize,
    sibling_files: Unused,
    // ---- GDAL 3.7 ----
    advise_read: Unused,
    // ---- GDAL 3.10 ----
    pub error: Option<ErrorCb>,
    pub clear_err: Option<ClearErrCb>,
}

unsafe extern "C" {
    /// cpl_error.h:163 `void CPLError(CPLErr, CPLErrorNum, const char *fmt, ...)`
    pub fn CPLError(e_err_class: c_int, err_no: c_int, fmt: *const c_char, ...);
    /// gdal.h:2089 `const char *GDALVersionInfo(const char *)`
    pub fn GDALVersionInfo(request: *const c_char) -> *const c_char;
    /// cpl_vsi.h:772
    pub fn VSIAllocFilesystemPluginCallbacksStruct() -> *mut PluginCallbacks;
    /// cpl_vsi.h:779
    pub fn VSIFreeFilesystemPluginCallbacksStruct(cb: *mut PluginCallbacks);
    /// cpl_vsi.h:788
    pub fn VSIInstallPluginHandler(prefix: *const c_char, cb: *const PluginCallbacks) -> c_int;
    /// cpl_vsi.h:281 `void *VSICalloc(size_t, size_t)`; a `read_dir` result is freed by
    /// GDAL with `CSLDestroy`, so it must come from GDAL's allocator.
    pub fn VSICalloc(n: usize, size: usize) -> *mut c_void;
    /// cpl_vsi.h:285 `char *VSIStrdup(const char *)`
    pub fn VSIStrdup(s: *const c_char) -> *mut c_char;
    /// cpl_string.h:55 `void CSLDestroy(char **)`
    pub fn CSLDestroy(list: *mut *mut c_char);
}
