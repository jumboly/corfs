//! The few GDAL C items this plugin uses, declared by hand (no `gdal-sys`/bindgen:
//! a generated binding pins one GDAL version's headers, and we need a dozen items).
//! Line numbers refer to the headers of GDAL 3.12.3. Everything platform-specific
//! about reaching GDAL is in this file; the rest of the crate is the same everywhere.
//!
//! # How the GDAL functions are found
//!
//! The plugin never links libgdal. It is loaded into a process that already has GDAL
//! (gdalinfo, QGIS, Python ...), and [`load`] looks the functions up at run time in the
//! GDAL module that is already there, the same way on every OS:
//!
//! - Windows: a DLL cannot leave symbols undefined, and linking an import library would
//!   tie the plugin to one DLL name, which differs between distributions (OSGeo4W/QGIS
//!   name it after the version, conda-forge and vcpkg `gdal.dll`). So the loaded modules
//!   are enumerated (`K32EnumProcessModules`) and the first that exports
//!   `GDALVersionInfo` is used (`GetProcAddress`). One binary for any GDAL ≥ 3.0.
//! - Linux / macOS: first the global symbol scope (`dlsym(RTLD_DEFAULT)`), which is what
//!   link-time lookup would give; then every loaded image (`dl_iterate_phdr` /
//!   `_dyld_get_image_name`, reopened with `RTLD_NOLOAD`). The second step matters when
//!   libgdal was loaded `RTLD_LOCAL` (Python's `ctypes` default; a library loaded only
//!   as a dependency of a local extension module): its symbols are then not in the
//!   global scope, and the earlier link-time scheme (`-undefined dynamic_lookup`) left
//!   them unresolved; measured on macOS + GDAL 3.12.3: the process crashed (SIGSEGV).
//!
//! When a process holds several different libgdal copies (e.g. a Python process with
//! both `osgeo` and a rasterio wheel's private copy), the first one found is used, which
//! need not be the one that loaded the plugin. Nothing identifies the caller portably.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

// `CPL_STDCALL` (cpl_port.h:331) is `__stdcall` with MSVC, which only differs from the C
// convention on 32-bit x86. Declaring those functions `extern "C"` below is right on
// every target this crate builds for; refuse the one where it would not be.
#[cfg(all(windows, target_arch = "x86"))]
compile_error!(
    "32-bit Windows is not supported: GDAL's CPL_STDCALL functions would need extern \"stdcall\""
);

/// `typedef GUIntBig vsi_l_offset;` (cpl_vsi.h:136)
pub type VsiLOffset = u64;

/// `VSIStatBufL` is `struct VSI_STAT64_T` (cpl_vsi.h:192): `struct stat` on macOS
/// (cpl_config.h:47), the layout-identical `stat64` on 64-bit Linux, and `__stat64` with
/// MSVC (GDAL's cmake/helpers/configure.cmake), which is what `libc::stat` mirrors on
/// Windows (its `st_mode` is `u16` there, hence the accessors below).
pub type VsiStatBufL = libc::stat;

// The casts below are no-ops on Linux (all `u32`) but not on macOS (`u16` mode) or
// Windows (`u16` mode, `i32` constants).

/// `S_IFMT` bits of a stat buffer, whatever the platform's integer types.
#[allow(clippy::unnecessary_cast)]
pub fn file_type(st: &VsiStatBufL) -> u32 {
    st.st_mode as u32 & libc::S_IFMT as u32
}
#[allow(clippy::unnecessary_cast)]
pub const S_IFREG: u32 = libc::S_IFREG as u32;
#[allow(clippy::unnecessary_cast)]
pub const S_IFDIR: u32 = libc::S_IFDIR as u32;

/// Fills the fields GDAL reads from a plugin's stat (it has zeroed the rest).
///
/// SAFETY: `st` points to a writable `VsiStatBufL`.
pub unsafe fn set_stat(st: *mut VsiStatBufL, dir: bool, size: u64) {
    let mode = if dir {
        S_IFDIR | 0o555
    } else {
        S_IFREG | 0o444
    };
    // SAFETY: by the caller's contract. The mode fits every platform's `st_mode` type.
    unsafe {
        (*st).st_mode = mode as _;
        (*st).st_size = i64::try_from(size).unwrap_or(i64::MAX) as _;
    }
}

/// Sets the C library's `errno`, which GDAL may read after a failed callback.
pub fn set_errno(e: c_int) {
    // SAFETY: the C library's thread-local errno location is always valid to write.
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = e
    }
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = e
    }
    // The plugin uses the shared UCRT (Rust's default), as GDAL builds do, so this is
    // the errno GDAL sees.
    #[cfg(windows)]
    unsafe {
        *win::_errno() = e
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
    let _ = e;
}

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
/// `#define VSI_STAT_NATURE_FLAG 0x2` (cpl_vsi.h:203)
pub const VSI_STAT_NATURE_FLAG: c_int = 0x2;
/// `#define VSI_STAT_SIZE_FLAG 0x4` (cpl_vsi.h:205)
pub const VSI_STAT_SIZE_FLAG: c_int = 0x4;

/// `#define VSIE_None 0` (cpl_vsi_error.h:29)
pub const VSIE_NONE: c_int = 0;
/// `#define VSIE_ObjectNotFound 8` (cpl_vsi_error.h:36)
pub const VSIE_OBJECT_NOT_FOUND: c_int = 8;

/// `VSILFILE` (cpl_vsi.h:131), opaque.
pub type VsiLFile = c_void;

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
/// cpl_vsi.h:644 `int (*)(void *pFile, int nRanges, void **ppData,
/// const vsi_l_offset *panOffsets, const size_t *panSizes)`
pub type ReadMultiRangeCb = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    *mut *mut c_void,
    *const VsiLOffset,
    *const usize,
) -> c_int;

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
    pub read_multi_range: Option<ReadMultiRangeCb>,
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

/// Oldest GDAL with everything this plugin needs: `VSIInstallPluginHandler`,
/// `VSIAllocFilesystemPluginCallbacksStruct`, and a `read_dir` that receives the
/// caller's limit all appeared in GDAL 3.0.
pub const MIN_VERSION_NUM: i64 = 3_00_00_00;
/// `GDAL_COMPUTE_VERSION(3,2,0)`: `nBufferSize` / `nCacheSize` / `sibling_files`.
const V3_2: i64 = 3_02_00_00;
/// `GDAL_COMPUTE_VERSION(3,10,0)`: `error` / `clear_err`.
const V3_10: i64 = 3_10_00_00;

/// Which optional groups of [`PluginCallbacks`] fields exist in a GDAL version, i.e.
/// may be written into the struct that version allocates.
#[derive(Debug, PartialEq, Eq)]
pub struct Fields {
    /// `n_buffer_size` / `n_cache_size` (3.2)
    pub buffering: bool,
    /// `error` / `clear_err` (3.10)
    pub error: bool,
}

impl Fields {
    /// `version` as `GDALVersionInfo("VERSION_NUM")` gives it.
    pub fn of(version: i64) -> Fields {
        Fields {
            buffering: version >= V3_2,
            error: version >= V3_10,
        }
    }
}

// ---------------------------------------------------------------------------------
// Functions, resolved at run time

/// What every GDAL has, needed to say that the rest is missing (too old a GDAL).
struct Basic {
    /// gdal.h:2089 `const char *CPL_STDCALL GDALVersionInfo(const char *)`
    version_info: unsafe extern "C" fn(*const c_char) -> *const c_char,
    /// cpl_error.h:163 `void CPLError(CPLErr, CPLErrorNum, const char *fmt, ...)`
    error: unsafe extern "C" fn(c_int, c_int, *const c_char, ...),
}

static BASIC: OnceLock<Basic> = OnceLock::new();
static API: OnceLock<Api> = OnceLock::new();

/// Declares the non-variadic GDAL functions once: a table of pointers filled by
/// [`load`], and a same-named `unsafe fn` per entry, so callers read like ordinary FFI.
macro_rules! gdal_api {
    ($( $(#[doc = $doc:literal])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?; )*) => {
        #[allow(non_snake_case)]
        struct Api {
            $( $name: unsafe extern "C" fn($($ty),*) $(-> $ret)?, )*
            /// cpl_vsi_error.h:76 `void VSIError(int err_no, const char *fmt, ...)`
            VSIError: unsafe extern "C" fn(c_int, *const c_char, ...),
        }

        impl Api {
            fn resolve(gdal: &Module) -> Result<Api, &'static str> {
                Ok(Api {
                    // SAFETY: each symbol is GDAL's function of that name, whose C
                    // signature (from the headers) is the one declared for it here.
                    $( $name: unsafe {
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($ty),*) $(-> $ret)?>(
                            gdal.symbol(concat!(stringify!($name), "\0"))?,
                        )
                    }, )*
                    // SAFETY: as above.
                    VSIError: unsafe {
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_int, *const c_char, ...)>(
                            gdal.symbol("VSIError\0")?,
                        )
                    },
                })
            }
        }

        $(
            $(#[doc = $doc])*
            ///
            /// # Safety
            /// As for the C function; and [`load`] must have succeeded.
            #[allow(non_snake_case)]
            #[inline]
            pub unsafe fn $name($($arg: $ty),*) $(-> $ret)? {
                unsafe { (api().$name)($($arg),*) }
            }
        )*
    };
}

gdal_api! {
    /// cpl_vsi.h:772
    fn VSIAllocFilesystemPluginCallbacksStruct() -> *mut PluginCallbacks;
    /// cpl_vsi.h:779
    fn VSIFreeFilesystemPluginCallbacksStruct(cb: *mut PluginCallbacks);
    /// cpl_vsi.h:788
    fn VSIInstallPluginHandler(prefix: *const c_char, cb: *const PluginCallbacks) -> c_int;
    /// cpl_vsi.h:281 `void *VSICalloc(size_t, size_t)`; a `read_dir` result is freed by
    /// GDAL with `CSLDestroy`, so it must come from GDAL's allocator.
    fn VSICalloc(n: usize, size: usize) -> *mut c_void;
    /// cpl_vsi.h:285 `char *VSIStrdup(const char *)`
    fn VSIStrdup(s: *const c_char) -> *mut c_char;
    /// cpl_string.h:55 `void CSLDestroy(char **)`
    fn CSLDestroy(list: *mut *mut c_char);
    /// cpl_vsi.h:143
    fn VSIFOpenL(name: *const c_char, access: *const c_char) -> *mut VsiLFile;
    /// cpl_vsi.h:148
    fn VSIFCloseL(fp: *mut VsiLFile) -> c_int;
    /// cpl_vsi.h:149
    fn VSIFSeekL(fp: *mut VsiLFile, offset: VsiLOffset, whence: c_int) -> c_int;
    /// cpl_vsi.h:153 `size_t VSIFReadL(void *, size_t, size_t, VSILFILE *)`
    fn VSIFReadL(buf: *mut c_void, size: usize, count: usize, fp: *mut VsiLFile) -> usize;
    /// cpl_vsi.h:213
    fn VSIStatExL(name: *const c_char, buf: *mut VsiStatBufL, flags: c_int) -> c_int;
    /// cpl_error.h:203 (`CPL_STDCALL`)
    fn CPLGetLastErrorMsg() -> *const c_char;
    /// cpl_vsi_error.h:76-81: the separate error state that `VSIStatExL` fills when
    /// given `VSI_STAT_SET_ERROR_FLAG` (e.g. the HTTP status), without a `CPLError`.
    fn VSIErrorReset();
    fn VSIGetLastErrorNo() -> c_int;
    fn VSIGetLastErrorMsg() -> *const c_char;
    /// cpl_error.h:204 (GDAL 2.3+, `CPL_STDCALL`): tells whether a call emitted an
    /// error, without resetting the application's error state to find out.
    fn CPLGetErrorCounter() -> u32;
}

fn api() -> &'static Api {
    // Callbacks are installed only after `load` succeeded, so this cannot fail there.
    API.get()
        .expect("corfs-gdal: GDAL functions used before load()")
}

/// Why [`load`] failed.
pub enum LoadError {
    /// No loaded module exports `GDALVersionInfo`: GDAL cannot even be told.
    NoGdal,
    /// GDAL is there, but lacks this function (older than this plugin needs).
    Missing(&'static str),
}

/// Finds the GDAL in this process and resolves every function. Idempotent; called
/// from the registration entry points before anything else here is used.
pub fn load() -> Result<(), LoadError> {
    if API.get().is_some() {
        return Ok(());
    }
    let gdal = Module::find().ok_or(LoadError::NoGdal)?;
    if BASIC.get().is_none() {
        // SAFETY: the symbols' C signatures are the ones declared in `Basic`.
        let basic = unsafe {
            Basic {
                version_info: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const c_char) -> *const c_char,
                >(
                    gdal.symbol("GDALVersionInfo\0")
                        .map_err(|_| LoadError::NoGdal)?,
                ),
                error: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(c_int, c_int, *const c_char, ...),
                >(gdal.symbol("CPLError\0").map_err(|_| LoadError::NoGdal)?),
            }
        };
        let _ = BASIC.set(basic);
    }
    let api = Api::resolve(&gdal).map_err(LoadError::Missing)?;
    let _ = API.set(api);
    Ok(())
}

/// `GDALVersionInfo(request)` as a string, if GDAL was found.
pub fn version_info(request: &CStr) -> Option<String> {
    let b = BASIC.get()?;
    // SAFETY: GDALVersionInfo returns a pointer to a NUL-terminated string owned by
    // GDAL (thread-local buffer), valid until the next call on this thread.
    unsafe {
        let p = (b.version_info)(request.as_ptr());
        (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

/// `CPLError(class, err_no, "%s", msg)`; nothing if GDAL was not found.
pub fn cpl_error(class: c_int, err_no: c_int, msg: &CStr) {
    if let Some(b) = BASIC.get() {
        // SAFETY: a constant "%s" format with one NUL-terminated string argument.
        unsafe { (b.error)(class, err_no, c"%s".as_ptr(), msg.as_ptr()) }
    }
}

/// `VSIError(err_no, "%s", msg)`.
///
/// # Safety
/// [`load`] must have succeeded.
pub unsafe fn vsi_error(err_no: c_int, msg: &CStr) {
    // SAFETY: "%s" with one NUL-terminated argument.
    unsafe { (api().VSIError)(err_no, c"%s".as_ptr(), msg.as_ptr()) }
}

// ---------------------------------------------------------------------------------
// Locating the GDAL module

/// A loaded module (shared library / DLL) to take GDAL's symbols from. Never closed:
/// the host keeps GDAL loaded for as long as it can call the plugin anyway.
struct Module(*mut c_void);

const PROBE: &CStr = c"GDALVersionInfo";

#[cfg(unix)]
impl Module {
    fn find() -> Option<Module> {
        // SAFETY: dlsym on the pseudo-handle with a NUL-terminated name.
        if !unsafe { libc::dlsym(libc::RTLD_DEFAULT, PROBE.as_ptr()) }.is_null() {
            return Some(Module(libc::RTLD_DEFAULT));
        }
        loaded_images().into_iter().find_map(|name| {
            // SAFETY: RTLD_NOLOAD only returns a handle to an image already loaded
            // (adding a reference), never loads or runs anything new.
            let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
            if h.is_null() {
                return None;
            }
            // SAFETY: valid handle and name.
            if unsafe { libc::dlsym(h, PROBE.as_ptr()) }.is_null() {
                // SAFETY: drops the reference taken just above.
                unsafe { libc::dlclose(h) };
                return None;
            }
            Some(Module(h))
        })
    }

    fn symbol(&self, name: &'static str) -> Result<*mut c_void, &'static str> {
        let c = CStr::from_bytes_with_nul(name.as_bytes()).map_err(|_| name)?;
        // SAFETY: valid handle (or RTLD_DEFAULT) and NUL-terminated name.
        let p = unsafe { libc::dlsym(self.0, c.as_ptr()) };
        if p.is_null() {
            Err(name.trim_end_matches('\0'))
        } else {
            Ok(p)
        }
    }
}

/// Paths of the shared objects loaded in this process, in load order.
#[cfg(target_os = "linux")]
fn loaded_images() -> Vec<std::ffi::CString> {
    unsafe extern "C" fn each(info: *mut libc::dl_phdr_info, _: usize, out: *mut c_void) -> c_int {
        // SAFETY: called by dl_iterate_phdr with a valid entry, and `out` is the Vec
        // passed below, used by this thread only for the duration of the call.
        unsafe {
            let name = (*info).dlpi_name;
            if !name.is_null() && *name != 0 {
                (*out.cast::<Vec<std::ffi::CString>>()).push(CStr::from_ptr(name).to_owned());
            }
        }
        0
    }
    let mut names = Vec::new();
    // SAFETY: the callback only reads the entry and pushes onto `names`.
    unsafe { libc::dl_iterate_phdr(Some(each), (&raw mut names).cast()) };
    names
}

#[cfg(target_vendor = "apple")]
fn loaded_images() -> Vec<std::ffi::CString> {
    // SAFETY: dyld's image list; a name is valid while its image stays loaded, and it
    // is copied at once. An image unloaded meanwhile gives null, which is skipped.
    unsafe {
        (0.._dyld_image_count())
            .filter_map(|i| {
                let p = _dyld_get_image_name(i);
                (!p.is_null()).then(|| CStr::from_ptr(p).to_owned())
            })
            .collect()
    }
}

// <mach-o/dyld.h>, in libSystem. Declared here because the `libc` crate deprecates its
// copies in favour of another crate, which would be a dependency for two functions.
#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(image_index: u32) -> *const c_char;
}

#[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
fn loaded_images() -> Vec<std::ffi::CString> {
    Vec::new()
}

#[cfg(windows)]
impl Module {
    fn find() -> Option<Module> {
        // SAFETY: plain Win32 calls; the module array is sized as told to the call, and
        // only the entries it reports as filled are read.
        unsafe {
            let process = win::GetCurrentProcess();
            let mut mods: Vec<*mut c_void> = vec![std::ptr::null_mut(); 512];
            loop {
                let bytes = (mods.len() * size_of::<*mut c_void>()) as u32;
                let mut needed = 0u32;
                if win::K32EnumProcessModules(process, mods.as_mut_ptr(), bytes, &mut needed) == 0 {
                    return None;
                }
                let n = needed as usize / size_of::<*mut c_void>();
                if n <= mods.len() {
                    mods.truncate(n);
                    break;
                }
                // More modules than slots (or loaded meanwhile): ask again, larger.
                mods = vec![std::ptr::null_mut(); n + 64];
            }
            mods.into_iter()
                .find(|&m| !win::GetProcAddress(m, PROBE.as_ptr()).is_null())
                .map(Module)
        }
    }

    fn symbol(&self, name: &'static str) -> Result<*mut c_void, &'static str> {
        let c = CStr::from_bytes_with_nul(name.as_bytes()).map_err(|_| name)?;
        // SAFETY: a module handle from EnumProcessModules and a NUL-terminated name.
        let p = unsafe { win::GetProcAddress(self.0, c.as_ptr()) };
        if p.is_null() {
            Err(name.trim_end_matches('\0'))
        } else {
            Ok(p)
        }
    }
}

/// The few Win32/CRT functions used above (kernel32 and the UCRT are linked by std).
#[cfg(windows)]
#[allow(non_snake_case)]
mod win {
    use std::ffi::{c_char, c_int, c_void};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentProcess() -> *mut c_void;
        /// psapi's EnumProcessModules, exported by kernel32 since Windows 7.
        pub fn K32EnumProcessModules(
            process: *mut c_void,
            modules: *mut *mut c_void,
            cb: u32,
            needed: *mut u32,
        ) -> c_int;
        pub fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    unsafe extern "C" {
        /// UCRT: the calling thread's `errno`.
        pub fn _errno() -> *mut c_int;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// The struct's size in pointer-sized slots in each GDAL version, from the history
    /// of `VSIFilesystemPluginCallbacksStruct` in cpl_vsi.h: 3.0 ends at `close` (18
    /// slots), 3.2 adds `nBufferSize`, `nCacheSize`, `sibling_files`, 3.7 `advise_read`,
    /// 3.10 `error` and `clear_err`; unchanged through 3.12.
    const HISTORY: &[(i64, usize)] = &[
        (3_00_00_00, 18),
        (3_01_00_00, 18),
        (3_02_00_00, 21),
        (3_06_00_00, 21),
        (3_07_00_00, 22),
        (3_09_00_00, 22),
        (3_10_00_00, 24),
        (3_11_00_00, 24),
        (3_12_00_00, 24),
        (3_12_03_00, 24),
    ];

    const P: usize = size_of::<*mut c_void>();

    #[test]
    fn mirror_matches_the_header_layout() {
        assert_eq!(offset_of!(PluginCallbacks, close), 17 * P);
        assert_eq!(offset_of!(PluginCallbacks, n_buffer_size), 18 * P);
        assert_eq!(offset_of!(PluginCallbacks, n_cache_size), 19 * P);
        assert_eq!(offset_of!(PluginCallbacks, sibling_files), 20 * P);
        assert_eq!(offset_of!(PluginCallbacks, advise_read), 21 * P);
        assert_eq!(offset_of!(PluginCallbacks, error), 22 * P);
        assert_eq!(offset_of!(PluginCallbacks, clear_err), 23 * P);
        assert_eq!(size_of::<PluginCallbacks>(), 24 * P);
    }

    /// Every field written for a version lies inside that version's struct, and every
    /// group the version has is used.
    #[test]
    fn fields_written_exist_in_each_version() {
        for &(v, slots) in HISTORY {
            let f = Fields::of(v);
            let end = |field_offset: usize| field_offset + P;
            let mut written = vec![end(offset_of!(PluginCallbacks, close))];
            if f.buffering {
                written.push(end(offset_of!(PluginCallbacks, n_cache_size)));
            }
            if f.error {
                written.push(end(offset_of!(PluginCallbacks, clear_err)));
            }
            let last = written.into_iter().max().unwrap();
            assert!(
                last <= slots * P,
                "GDAL {v}: writes up to {last}, struct is {}",
                slots * P
            );
            assert_eq!(f.buffering, slots >= 21, "GDAL {v}");
            assert_eq!(f.error, slots >= 24, "GDAL {v}");
        }
        assert!(
            Fields::of(MIN_VERSION_NUM)
                == Fields {
                    buffering: false,
                    error: false
                }
        );
    }
}
