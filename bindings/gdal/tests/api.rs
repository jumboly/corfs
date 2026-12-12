//! Tests through GDAL's C API inside this process: libgdal is loaded with `dlopen`
//! (located with `gdal-config`), and loads the plugin from GDAL_DRIVER_PATH exactly
//! as a GDAL application would. Skipped with a message when GDAL is missing.

mod common;

use common::*;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// GDAL C functions used here (cpl_vsi.h / cpl_conv.h / gdal.h of 3.12.3).
#[derive(Clone, Copy)]
struct Gdal {
    open: unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void,
    read: unsafe extern "C" fn(*mut c_void, usize, usize, *mut c_void) -> usize,
    seek: unsafe extern "C" fn(*mut c_void, u64, c_int) -> c_int,
    tell: unsafe extern "C" fn(*mut c_void) -> u64,
    eof: unsafe extern "C" fn(*mut c_void) -> c_int,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
    from_mem: unsafe extern "C" fn(*const c_char, *mut u8, u64, c_int) -> *mut c_void,
    open_count: unsafe extern "C" fn() -> usize,
}

struct Env {
    gdal: Gdal,
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

/// Loads libgdal and the plugin once per process; `None` if GDAL is not installed.
fn env(test: &str) -> Option<&'static Env> {
    static ENV: OnceLock<Option<Env>> = OnceLock::new();
    let e = ENV.get_or_init(|| {
        if !gdal_available(test) {
            return None;
        }
        Some(load())
    });
    e.as_ref()
}

/// Symbol `name` of `h` as a function pointer of type `F`.
///
/// SAFETY: `F` must be a function pointer type with the symbol's real signature.
unsafe fn sym<F: Copy>(h: *mut c_void, name: &CStr) -> F {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    let p = unsafe { libc::dlsym(h, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} not found");
    unsafe { std::mem::transmute_copy(&p) }
}

fn load() -> Env {
    let prefix = std::process::Command::new("gdal-config")
        .arg("--prefix")
        .output()
        .expect("gdal-config");
    let prefix = String::from_utf8(prefix.stdout).unwrap();
    let lib = Path::new(prefix.trim())
        .join("lib")
        .join(format!("libgdal{}", std::env::consts::DLL_SUFFIX));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let plugins = plugin_dir(&dir);
    // SAFETY: test-only FFI. Each symbol is looked up by name and transmuted to the
    // signature declared in GDAL's headers; RTLD_GLOBAL makes libgdal's symbols visible
    // to the plugin, which resolves them at load time instead of linking libgdal.
    unsafe {
        let c = CString::new(lib.to_str().unwrap()).unwrap();
        let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
        assert!(!h.is_null(), "dlopen {}", lib.display());
        let set_config: unsafe extern "C" fn(*const c_char, *const c_char) =
            sym(h, c"CPLSetConfigOption");
        let all_register: unsafe extern "C" fn() = sym(h, c"GDALAllRegister");
        let p = CString::new(plugins.to_str().unwrap()).unwrap();
        set_config(c"GDAL_DRIVER_PATH".as_ptr(), p.as_ptr());
        all_register();
        // The library GDAL just loaded; dlopen of the same path returns that instance.
        let plugin = plugins.join(format!("gdal_corfs{}", std::env::consts::DLL_SUFFIX));
        let pc = CString::new(plugin.to_str().unwrap()).unwrap();
        let ph = libc::dlopen(pc.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
        assert!(!ph.is_null(), "GDAL did not load the plugin");
        let gdal = Gdal {
            open: sym(h, c"VSIFOpenL"),
            read: sym(h, c"VSIFReadL"),
            seek: sym(h, c"VSIFSeekL"),
            tell: sym(h, c"VSIFTellL"),
            eof: sym(h, c"VSIFEofL"),
            close: sym(h, c"VSIFCloseL"),
            from_mem: sym(h, c"VSIFileFromMemBuffer"),
            open_count: sym(ph, c"corfs_gdal_archive_open_count"),
        };
        Env {
            gdal,
            _tmp: tmp,
            dir,
        }
    }
}

/// Tests that read the process-wide archive counter must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

/// Deterministic, file-specific content.
fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn pack(env: &Env, name: &str, files: &[(String, Vec<u8>)]) -> PathBuf {
    let src = env.dir.join(format!("{name}.src"));
    for (p, data) in files {
        let p = src.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
    let dst = env.dir.join(name);
    corfs::pack_dir(&src, &dst, corfs::WriteOptions::default()).unwrap();
    dst
}

fn cs(s: &str) -> CString {
    CString::new(s).unwrap()
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Read(usize, usize),
    Seek(u64, c_int),
}

/// What a handle reports after an operation: (return value, data read, tell, eof).
fn apply(g: &Gdal, f: *mut c_void, op: Op) -> (i64, Vec<u8>, u64, c_int) {
    // SAFETY: `f` is an open VSILFILE; the buffer holds size * count bytes.
    unsafe {
        let (ret, data) = match op {
            Op::Read(size, count) => {
                let mut buf = vec![0u8; size * count];
                let n = (g.read)(buf.as_mut_ptr().cast(), size, count, f);
                buf.truncate(n * size);
                (n as i64, buf)
            }
            Op::Seek(off, whence) => ((g.seek)(f, off, whence) as i64, Vec::new()),
        };
        (ret, data, (g.tell)(f), (g.eof)(f))
    }
}

/// Our handle must behave like GDAL's own `/vsimem/` on the same bytes: return values,
/// position and end-of-file flag after every step (set only by a read that hits the
/// end, cleared by seek; a partial element is consumed).
#[test]
fn eof_and_positions_match_vsimem() {
    let Some(env) = env("eof_and_positions_match_vsimem") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let g = &env.gdal;
    let data = content(1, 1000);
    let archive = pack(env, "eof.corfs", &[("d/f.bin".into(), data.clone())]);
    // GDAL keeps pointing at this buffer (not owned), so it must outlive the test.
    let mem: &'static mut [u8] = Vec::leak(data.clone());
    let mem_name = cs("/vsimem/corfs-eof-test.bin");
    // SAFETY: valid buffer and name; the returned handle is closed at once.
    unsafe {
        let h = (g.from_mem)(mem_name.as_ptr(), mem.as_mut_ptr(), mem.len() as u64, 0);
        assert!(!h.is_null());
        (g.close)(h);
    }
    let ours_name = cs(&format!("/vsicorfs/{}/d/f.bin", archive.display()));
    let (set, cur, end) = (libc::SEEK_SET, libc::SEEK_CUR, libc::SEEK_END);
    let script = [
        Op::Read(1, 10),
        Op::Read(100, 9),
        Op::Read(1, 90), // exactly to the end: not yet EOF
        Op::Read(1, 1),  // past it: EOF
        Op::Read(1, 1),
        Op::Seek(0, set), // clears EOF
        Op::Read(7, 200), // 142 whole elements, 6 bytes of a partial one consumed
        Op::Seek(0, end),
        Op::Read(1, 0),
        Op::Read(0, 5),
        Op::Read(1, 1),
        Op::Seek(2000, set), // beyond the end is allowed
        Op::Read(1, 5),
        Op::Seek(10, cur),
        Op::Seek(990, set),
        Op::Read(4, 5),
        Op::Seek(5, set),
        Op::Read(995, 1),
        Op::Read(1, 1),
    ];
    // SAFETY: valid names and modes; handles closed at the end.
    unsafe {
        let ours = (g.open)(ours_name.as_ptr(), c"rb".as_ptr());
        let theirs = (g.open)(mem_name.as_ptr(), c"rb".as_ptr());
        assert!(!ours.is_null() && !theirs.is_null());
        for (i, op) in script.iter().enumerate() {
            let a = apply(g, ours, *op);
            let b = apply(g, theirs, *op);
            assert_eq!(a, b, "step {i}: {op:?} (ours, /vsimem/)");
        }
        assert_eq!((g.close)(ours), 0);
        assert_eq!((g.close)(theirs), 0);
        // Write and update modes are refused without crashing.
        for mode in [c"wb", c"r+b", c"ab", c"w+"] {
            assert!(
                (g.open)(ours_name.as_ptr(), mode.as_ptr()).is_null(),
                "{mode:?}"
            );
        }
        let missing = cs(&format!("/vsicorfs/{}/d/missing.bin", archive.display()));
        assert!((g.open)(missing.as_ptr(), c"rb".as_ptr()).is_null());
    }
}

/// Threads open and read different files of one archive at once, with seeks and odd
/// chunk sizes, and check every byte; the archive is mapped once for all of them.
#[test]
fn concurrent_reads_share_one_mapping() {
    let Some(env) = env("concurrent_reads_share_one_mapping") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let g = env.gdal;
    let files: Vec<(String, Vec<u8>)> = (0..16u64)
        .map(|i| {
            let len = [0, 1, 4095, 4096, 70_000, 1 << 20, 3 << 20][i as usize % 7] + i as usize;
            (format!("d{}/f{i:02}.bin", i % 3), content(i + 100, len))
        })
        .collect();
    let archive = pack(env, "many.corfs", &files);
    // SAFETY: plain call.
    let before = unsafe { (g.open_count)() };
    std::thread::scope(|s| {
        for t in 0..8usize {
            let files = &files;
            let archive = &archive;
            s.spawn(move || {
                for it in 0..30usize {
                    let (name, want) = &files[(t * 5 + it * 3) % files.len()];
                    let path = cs(&format!("/vsicorfs/{}/{name}", archive.display()));
                    // SAFETY: valid name/mode; the handle is used by this thread only
                    // and closed below; buffers hold size * count bytes.
                    unsafe {
                        let f = (g.open)(path.as_ptr(), c"rb".as_ptr());
                        assert!(!f.is_null(), "{name}");
                        // Sequential read in uneven chunks.
                        let mut got = Vec::with_capacity(want.len());
                        let chunk = 1 + (t * 977 + it * 131) % 65_536;
                        let mut buf = vec![0u8; chunk];
                        loop {
                            let n = (g.read)(buf.as_mut_ptr().cast(), 1, chunk, f);
                            got.extend_from_slice(&buf[..n]);
                            if n < chunk {
                                break;
                            }
                        }
                        assert!(got == *want, "{name}: content differs");
                        assert_eq!((g.eof)(f), 1);
                        // Random access.
                        for k in 0..20usize {
                            if want.is_empty() {
                                break;
                            }
                            let off = (k * 7919 + t * 104_729 + it) % want.len();
                            let len = (want.len() - off).min(1 + k * 313);
                            assert_eq!((g.seek)(f, off as u64, libc::SEEK_SET), 0);
                            let mut b = vec![0u8; len];
                            assert_eq!((g.read)(b.as_mut_ptr().cast(), 1, len, f), len);
                            assert!(b[..] == want[off..off + len], "{name} at {off}");
                        }
                        assert_eq!((g.close)(f), 0);
                    }
                }
            });
        }
    });
    // SAFETY: plain call.
    let after = unsafe { (g.open_count)() };
    assert_eq!(
        after - before,
        1,
        "the archive should be mapped once for all threads"
    );
}
