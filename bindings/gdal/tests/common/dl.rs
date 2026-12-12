//! Loading libgdal into the test process and looking up functions: `dlopen`/`dlsym` on
//! Unix, `LoadLibraryW`/`GetProcAddress` on Windows.

use std::ffi::{CStr, c_void};
use std::path::PathBuf;

/// A loaded library; never unloaded (GDAL is used until the process ends).
#[derive(Clone, Copy)]
pub struct Lib(*mut c_void);

// SAFETY: a module handle is a process-wide value, usable from any thread.
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

impl Lib {
    /// Symbol `name` as a function pointer of type `F`.
    ///
    /// SAFETY: `F` must be a function pointer type with the symbol's real signature.
    pub unsafe fn sym<F: Copy>(self, name: &CStr) -> F {
        unsafe { self.try_sym(name) }.unwrap_or_else(|| panic!("{name:?} not found"))
    }

    /// Like [`Lib::sym`], `None` if the library has no such symbol.
    ///
    /// SAFETY: as for [`Lib::sym`].
    pub unsafe fn try_sym<F: Copy>(self, name: &CStr) -> Option<F> {
        assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
        let p = unsafe { raw_sym(self.0, name) };
        (!p.is_null()).then(|| unsafe { std::mem::transmute_copy(&p) })
    }
}

/// Where the libgdal of the GDAL tools on PATH is: `CORFS_GDAL_LIB` if set, else
/// found next to the tools (Windows) or through `gdal-config` (Unix), else the bare
/// file name for the dynamic loader's own search (Debian/Ubuntu keep it in a multiarch
/// directory that `gdal-config --prefix` does not name).
pub fn libgdal_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CORFS_GDAL_LIB") {
        return p.into();
    }
    if cfg!(windows) {
        // The core DLL sits with gdalinfo.exe: `gdal.dll` (conda-forge, vcpkg,
        // GISInternals) or `gdal<MAJOR><MINOR>.dll` (OSGeo4W, QGIS).
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            if !dir.join("gdalinfo.exe").is_file() {
                continue;
            }
            let found = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .find(|e| {
                    let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                    n.strip_prefix("gdal")
                        .and_then(|r| r.strip_suffix(".dll"))
                        .is_some_and(|mid| mid.chars().all(|c| c.is_ascii_digit()))
                });
            if let Some(e) = found {
                return e.path();
            }
        }
        panic!("no gdal*.dll next to a gdalinfo.exe on PATH; set CORFS_GDAL_LIB");
    }
    let name = format!("libgdal{}", std::env::consts::DLL_SUFFIX);
    let prefix = std::process::Command::new("gdal-config")
        .arg("--prefix")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    match prefix {
        Some(p) if PathBuf::from(&p).join("lib").join(&name).exists() => {
            PathBuf::from(p).join("lib").join(name)
        }
        _ => PathBuf::from(name),
    }
}

#[cfg(unix)]
mod imp {
    use super::Lib;
    use std::ffi::{CStr, CString, c_void};
    use std::path::Path;

    /// `dlopen` with `RTLD_GLOBAL` (like a program linked to libgdal) or `RTLD_LOCAL`
    /// (like `ctypes`, or a library pulled in by a Python extension module).
    pub fn open(path: &Path, global: bool) -> Lib {
        let c = CString::new(path.to_str().unwrap()).unwrap();
        let scope = if global {
            libc::RTLD_GLOBAL
        } else {
            libc::RTLD_LOCAL
        };
        // SAFETY: loads a library by path; its initialisers are GDAL's own.
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | scope) };
        assert!(!h.is_null(), "dlopen {}", path.display());
        Lib(h)
    }

    /// The already loaded library with this file name, if any (`RTLD_NOLOAD`).
    pub fn loaded(path: &Path) -> Option<Lib> {
        let c = CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: RTLD_NOLOAD never loads anything.
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
        (!h.is_null()).then_some(Lib(h))
    }

    pub unsafe fn raw_sym(h: *mut c_void, name: &CStr) -> *mut c_void {
        unsafe { libc::dlsym(h, name.as_ptr()) }
    }
}

#[cfg(windows)]
mod imp {
    use super::Lib;
    use std::ffi::{CStr, c_char, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    /// `LoadLibraryW`; Windows has no global/local symbol scopes.
    pub fn open(path: &Path, _global: bool) -> Lib {
        // SAFETY: loads a library by path; its initialisers are GDAL's own.
        let h = unsafe { LoadLibraryW(wide(path).as_ptr()) };
        assert!(
            !h.is_null(),
            "LoadLibraryW {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        Lib(h)
    }

    /// The loaded module with this file name, if any. By file name only: GDAL may
    /// have spelled the directory with other separators than the test.
    pub fn loaded(path: &Path) -> Option<Lib> {
        let name = Path::new(path.file_name()?);
        // SAFETY: looks up a module without loading it.
        let h = unsafe { GetModuleHandleW(wide(name).as_ptr()) };
        (!h.is_null()).then_some(Lib(h))
    }

    pub unsafe fn raw_sym(h: *mut c_void, name: &CStr) -> *mut c_void {
        unsafe { GetProcAddress(h, name.as_ptr()) }
    }
}

// Not every test file uses both (`#![allow(dead_code)]` does not cover imports).
use imp::raw_sym;
#[allow(unused_imports)]
pub use imp::{loaded, open};
