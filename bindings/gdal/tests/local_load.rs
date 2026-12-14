//! libgdal loaded with `RTLD_LOCAL`, as Python's `ctypes` does and as a library pulled
//! in by a Python extension module is: its symbols are then not in the process's global
//! scope. The plugin must still find GDAL (`ffi::load` looks through the loaded images)
//! instead of crashing, which the earlier link-time lookup did on macOS. A test file of
//! its own because it needs a process where libgdal was never loaded globally.
//! Unix only: Windows has no such scopes.
#![cfg(unix)]

mod common;

use common::*;
use std::ffi::{CString, c_char, c_int, c_void};

#[test]
fn plugin_finds_a_locally_loaded_gdal() {
    if !gdal_available("plugin_finds_a_locally_loaded_gdal") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = real_dir(tmp.path());
    let plugins = plugin_dir(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("d")).unwrap();
    std::fs::write(src.join("d/x.txt"), b"hello").unwrap();
    let archive = dir.join("a.corfs");
    corfs::pack_dir(&src, &archive, Default::default()).unwrap();

    // SAFETY: test-only FFI with the signatures of GDAL's headers; the buffer holds
    // the 16 bytes asked for; the handle is closed.
    unsafe {
        let h = dl::open(&dl::libgdal_path(), false);
        assert!(
            libc::dlsym(libc::RTLD_DEFAULT, c"GDALVersionInfo".as_ptr()).is_null(),
            "libgdal is in the global scope already; this test would prove nothing"
        );
        let set_config: unsafe extern "C" fn(*const c_char, *const c_char) =
            h.sym(c"CPLSetConfigOption");
        let all_register: unsafe extern "C" fn() = h.sym(c"GDALAllRegister");
        let open: unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void =
            h.sym(c"VSIFOpenL");
        let read: unsafe extern "C" fn(*mut c_void, usize, usize, *mut c_void) -> usize =
            h.sym(c"VSIFReadL");
        let close: unsafe extern "C" fn(*mut c_void) -> c_int = h.sym(c"VSIFCloseL");
        let p = CString::new(plugins.to_str().unwrap()).unwrap();
        set_config(c"GDAL_DRIVER_PATH".as_ptr(), p.as_ptr());
        all_register();
        let name = CString::new(format!("/vsicorfs/{}/d/x.txt", archive.display())).unwrap();
        let f = open(name.as_ptr(), c"rb".as_ptr());
        assert!(!f.is_null(), "/vsicorfs/ not registered");
        let mut buf = [0u8; 16];
        let n = read(buf.as_mut_ptr().cast(), 1, buf.len(), f);
        assert_eq!(&buf[..n], b"hello");
        close(f);
    }
}
