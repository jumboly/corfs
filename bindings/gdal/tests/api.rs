//! Tests through GDAL's C API inside this process: libgdal is loaded with `dlopen`
//! (located with `gdal-config`), and loads the plugin from GDAL_DRIVER_PATH exactly
//! as a GDAL application would. Skipped with a message when GDAL is missing.

mod common;

use common::http;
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
    stat: unsafe extern "C" fn(*const c_char, *mut libc::stat) -> c_int,
    read_dir: unsafe extern "C" fn(*const c_char) -> *mut *mut c_char,
    csl_destroy: unsafe extern "C" fn(*mut *mut c_char),
    curl_clear_cache: unsafe extern "C" fn(),
    last_error_msg: unsafe extern "C" fn() -> *const c_char,
    error_reset: unsafe extern "C" fn(),
    ferror: unsafe extern "C" fn(*mut c_void) -> c_int,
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
            stat: sym(h, c"VSIStatL"),
            read_dir: sym(h, c"VSIReadDir"),
            csl_destroy: sym(h, c"CSLDestroy"),
            curl_clear_cache: sym(h, c"VSICurlClearCache"),
            last_error_msg: sym(h, c"CPLGetLastErrorMsg"),
            error_reset: sym(h, c"CPLErrorReset"),
            ferror: sym(h, c"VSIFErrorL"),
        };
        // A failed request is one request (see tests/remote.rs).
        set_config(c"GDAL_HTTP_MAX_RETRY".as_ptr(), c"0".as_ptr());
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
    let data = content(1, 1000);
    let archive = pack(env, "eof.corfs", &[("d/f.bin".into(), data.clone())]);
    behaves_like_vsimem(env, &format!("/vsicorfs/{}", archive.display()), &data);
}

/// A file in GDAL's `/vsimem/` holding `data`; GDAL does not copy the buffer, so it
/// is leaked to outlive every use.
fn to_vsimem(g: &Gdal, name: &str, data: &[u8]) -> CString {
    let mem: &'static mut [u8] = Vec::leak(data.to_vec());
    let name = cs(name);
    // SAFETY: valid buffer and name; the returned handle is closed at once.
    unsafe {
        let h = (g.from_mem)(name.as_ptr(), mem.as_mut_ptr(), mem.len() as u64, 0);
        assert!(!h.is_null());
        (g.close)(h);
    }
    name
}

/// The script of `eof_and_positions_match_vsimem` on `<archive>/d/f.bin`, which must
/// hold `data` (1000 bytes), against `/vsimem/` holding the same bytes.
fn behaves_like_vsimem(env: &Env, archive: &str, data: &[u8]) {
    let g = &env.gdal;
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mem_name = to_vsimem(g, &format!("/vsimem/corfs-eof-test-{n}.bin"), data);
    let ours_name = cs(&format!("{archive}/d/f.bin"));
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
        let missing = cs(&format!("{archive}/d/missing.bin"));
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

// ---------------------------------------------------------------------------------
// Archives behind another GDAL file system (stage 2)

/// Whole contents of a VSI file, or `None` if it cannot be opened.
fn read_all(g: &Gdal, path: &str) -> Option<Vec<u8>> {
    let p = cs(path);
    // SAFETY: valid name/mode; the handle is closed before returning.
    unsafe {
        let f = (g.open)(p.as_ptr(), c"rb".as_ptr());
        if f.is_null() {
            return None;
        }
        let mut out = Vec::new();
        let mut buf = vec![0u8; 40_000];
        loop {
            let n = (g.read)(buf.as_mut_ptr().cast(), 1, buf.len(), f);
            out.extend_from_slice(&buf[..n]);
            if n < buf.len() {
                break;
            }
        }
        (g.close)(f);
        Some(out)
    }
}

/// `VSIStatL`: `Some((is_dir, size))`.
fn stat(g: &Gdal, path: &str) -> Option<(bool, u64)> {
    let p = cs(path);
    // SAFETY: `struct stat` is plain data that GDAL fills.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { (g.stat)(p.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((
        st.st_mode & libc::S_IFMT == libc::S_IFDIR,
        st.st_size as u64,
    ))
}

fn list(g: &Gdal, path: &str) -> Vec<String> {
    let p = cs(path);
    // SAFETY: VSIReadDir returns a NULL-terminated list (or null) freed with CSLDestroy.
    unsafe {
        let l = (g.read_dir)(p.as_ptr());
        let mut out = Vec::new();
        let mut i = 0;
        while !l.is_null() && !(*l.add(i)).is_null() {
            out.push(CStr::from_ptr(*l.add(i)).to_string_lossy().into_owned());
            i += 1;
        }
        (g.csl_destroy)(l);
        out.sort();
        out
    }
}

fn last_error(g: &Gdal) -> String {
    // SAFETY: GDAL returns a NUL-terminated thread-local string.
    unsafe { CStr::from_ptr((g.last_error_msg)()) }
        .to_string_lossy()
        .into_owned()
}

/// A served directory under the test's temporary directory.
fn serve(env: &Env, name: &str) -> (PathBuf, http::Server) {
    let www = env.dir.join(name);
    std::fs::create_dir_all(&www).unwrap();
    let srv = http::Server::start(&www);
    (www, srv)
}

/// An archive inside `/vsimem/`: no file system, no network. Inner files, listings,
/// stat and the eof/position behaviour are the same as for a local archive, and many
/// accesses open the archive once per spelling.
#[test]
fn archive_in_vsimem() {
    let Some(env) = env("archive_in_vsimem") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let g = &env.gdal;
    let eof_data = content(1, 1000);
    let mut files: Vec<(String, Vec<u8>)> = (0..12u64)
        .map(|i| {
            let name = format!("dir{}/f{i}.bin", i % 3);
            (name, content(i + 7, (i as usize) * 5000))
        })
        .collect();
    files.push(("d/f.bin".into(), eof_data.clone()));
    let local = pack(env, "mem.corfs", &files);
    to_vsimem(
        g,
        "/vsimem/corfs/mem.corfs",
        &std::fs::read(&local).unwrap(),
    );
    // SAFETY: plain call.
    let before = unsafe { (g.open_count)() };
    for root in [
        "/vsicorfs/{/vsimem/corfs/mem.corfs}",
        "/vsicorfs//vsimem/corfs/mem.corfs",
    ] {
        for (name, want) in &files {
            let path = format!("{root}/{name}");
            assert!(read_all(g, &path).unwrap() == *want, "{path}");
            assert_eq!(stat(g, &path), Some((false, want.len() as u64)));
        }
        assert_eq!(stat(g, &format!("{root}/dir1")), Some((true, 0)));
        assert_eq!(stat(g, &format!("{root}/nope")), None);
        assert_eq!(list(g, root), ["d", "dir0", "dir1", "dir2"]);
        assert_eq!(
            list(g, &format!("{root}/dir1")),
            ["f1.bin", "f10.bin", "f4.bin", "f7.bin"]
        );
        behaves_like_vsimem(env, root, &eof_data);
    }
    // SAFETY: plain call.
    let after = unsafe { (g.open_count)() };
    // Braces only delimit: both spellings name the archive `/vsimem/corfs/mem.corfs`.
    assert_eq!(after - before, 1);
}

/// GDAL's `/vsicurl/` keeps an object's size and downloaded regions per process, not
/// per handle: opening the same URL again costs no request. `VsiSource` relies on
/// this to open extra handles freely (one per sequential stream).
#[test]
fn repeated_opens_of_a_url_cost_no_requests() {
    if !curl_available("repeated_opens_of_a_url_cost_no_requests") {
        return;
    }
    let Some(env) = env("repeated_opens_of_a_url_cost_no_requests") else {
        return;
    };
    let g = &env.gdal;
    let (www, srv) = serve(env, "www-reopen");
    std::fs::write(www.join("x.bin"), content(3, 100_000)).unwrap();
    let url = cs(&format!("/vsicurl/{}", srv.url("x.bin")));
    for _ in 0..5 {
        // SAFETY: valid name/mode; 10 bytes into a 10-byte buffer; closed after.
        unsafe {
            let f = (g.open)(url.as_ptr(), c"rb".as_ptr());
            assert!(!f.is_null());
            let mut b = [0u8; 10];
            assert_eq!((g.read)(b.as_mut_ptr().cast(), 1, 10, f), 10);
            (g.close)(f);
        }
    }
    let log = srv.take_log();
    eprintln!("5 opens + reads of one URL: {log:?}");
    // One HEAD (size) and one ranged GET (the first 16 KiB chunk), whatever the
    // number of opens; besides, GDAL tries once to list the parent directory (`GET /`).
    let heads = log.iter().filter(|r| r.method == "HEAD").count();
    let ranged = log.iter().filter(|r| r.range.is_some()).count();
    assert_eq!((heads, ranged, log.len()), (1, 1, 3), "{log:?}");
}

/// The eof/position script against an archive behind `/vsicurl/`.
#[test]
fn remote_archive_behaves_like_vsimem() {
    if !curl_available("remote_archive_behaves_like_vsimem") {
        return;
    }
    let Some(env) = env("remote_archive_behaves_like_vsimem") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let data = content(1, 1000);
    let (www, srv) = serve(env, "www-eof");
    let a = pack(env, "eof-remote.corfs", &[("d/f.bin".into(), data.clone())]);
    std::fs::copy(a, www.join("eof.corfs")).unwrap();
    let root = format!("/vsicorfs/{{/vsicurl/{}}}", srv.url("eof.corfs"));
    behaves_like_vsimem(env, &root, &data);
}

/// Threads read different inner files of one archive behind `/vsicurl/` at once,
/// sequentially and at random offsets; every byte is checked and the archive is
/// opened once for all of them.
#[test]
fn concurrent_reads_of_a_remote_archive() {
    if !curl_available("concurrent_reads_of_a_remote_archive") {
        return;
    }
    let Some(env) = env("concurrent_reads_of_a_remote_archive") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let g = env.gdal;
    let files: Vec<(String, Vec<u8>)> = (0..12u64)
        .map(|i| {
            let len = [0, 1, 4095, 16_384, 70_000, 300_000][i as usize % 6] + i as usize;
            (format!("d{}/f{i:02}.bin", i % 3), content(i + 200, len))
        })
        .collect();
    let (www, srv) = serve(env, "www-threads");
    std::fs::copy(pack(env, "threads.corfs", &files), www.join("t.corfs")).unwrap();
    let root = format!("/vsicorfs/{{/vsicurl/{}}}", srv.url("t.corfs"));
    // SAFETY: plain call.
    let before = unsafe { (g.open_count)() };
    std::thread::scope(|s| {
        for t in 0..8usize {
            let (files, root) = (&files, &root);
            s.spawn(move || {
                for it in 0..6usize {
                    let (name, want) = &files[(t * 5 + it * 7) % files.len()];
                    let got = read_all(&g, &format!("{root}/{name}")).unwrap();
                    assert!(got == *want, "{name}: content differs");
                    let path = cs(&format!("{root}/{name}"));
                    // SAFETY: valid name/mode; the handle stays on this thread and is
                    // closed below; buffers hold `len` bytes.
                    unsafe {
                        let f = (g.open)(path.as_ptr(), c"rb".as_ptr());
                        assert!(!f.is_null(), "{name}");
                        for k in 0..8usize {
                            if want.is_empty() {
                                break;
                            }
                            let off = (k * 7919 + t * 104_729 + it) % want.len();
                            let len = (want.len() - off).min(1 + k * 3001);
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
    // Opened once although GDAL's stat, which runs before the registry, may send one
    // HEAD per thread on a cold start (GDAL does not merge concurrent first stats).
    assert_eq!(after - before, 1, "the archive should be opened once");
    let heads = srv.take_log().iter().filter(|r| r.method == "HEAD").count();
    assert!((1..=8).contains(&heads), "{heads}");
}

/// Files with the same names and sizes in each version, so two versions give archives
/// with the same layout and length but different index blocks (the file CRCs differ).
/// Two directories of 1,500 entries each, so that they lie in different index blocks.
fn versioned(version: u8, extra: usize) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = (0..3000)
        .map(|i| {
            let dir = if i < 1500 { "a" } else { "z" };
            (format!("{dir}/f{i:04}.txt"), vec![version; 20])
        })
        .collect();
    files.push(("big.bin".into(), vec![version; 100_000 + extra]));
    files
}

/// An object replaced while the archive is cached: an index block fetched afterwards
/// fails its CRC (the root came from the old object), reported as an error rather
/// than a wrong answer. After `VSICurlClearCache` GDAL's stat sees the new size, and
/// the plugin opens the new archive.
#[test]
fn replaced_remote_object() {
    if !curl_available("replaced_remote_object") {
        return;
    }
    let Some(env) = env("replaced_remote_object") else {
        return;
    };
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let g = &env.gdal;
    let (www, srv) = serve(env, "www-replace");
    let v1 = pack(env, "v1.corfs", &versioned(1, 0));
    let v2 = pack(env, "v2.corfs", &versioned(2, 0));
    let v3 = pack(env, "v3.corfs", &versioned(3, 5000));
    let len = |p: &Path| std::fs::metadata(p).unwrap().len();
    assert_eq!(len(&v1), len(&v2));
    assert_ne!(len(&v1), len(&v3));
    let target = www.join("r.corfs");
    std::fs::copy(&v1, &target).unwrap();
    let root = format!("/vsicorfs/{{/vsicurl/{}}}", srv.url("r.corfs"));
    assert_eq!(
        read_all(g, &format!("{root}/a/f0000.txt")).unwrap(),
        [1; 20]
    );

    // Same length and no Last-Modified: GDAL's cached size still matches, so the
    // cached archive (with the old root) stays in use.
    std::fs::copy(&v2, &target).unwrap();
    // SAFETY: plain call.
    unsafe { (g.error_reset)() };
    assert_eq!(stat(g, &format!("{root}/z/f2999.txt")), None);
    let msg = last_error(g);
    assert!(
        msg.contains("index block") && msg.contains("CRC-32C mismatch"),
        "{msg}"
    );
    eprintln!("replaced object -> {msg}");

    // A different length, and GDAL's cache cleared: picked up.
    std::fs::copy(&v3, &target).unwrap();
    // SAFETY: plain call.
    unsafe { (g.curl_clear_cache)() };
    assert_eq!(
        read_all(g, &format!("{root}/z/f2999.txt")).unwrap(),
        [3; 20]
    );
    assert_eq!(
        read_all(g, &format!("{root}/big.bin")).unwrap(),
        [3; 105_000]
    );
}

/// A transfer cut short while reading an inner file (after the archive opened fine):
/// a short read with the error flag set and a message; no crash, no hang.
#[test]
fn truncated_transfer_during_a_read() {
    if !curl_available("truncated_transfer_during_a_read") {
        return;
    }
    let Some(env) = env("truncated_transfer_during_a_read") else {
        return;
    };
    let g = &env.gdal;
    let (www, srv) = serve(env, "www-trunc");
    let a = pack(env, "trunc.corfs", &[("x.bin".into(), content(9, 2 << 20))]);
    std::fs::copy(a, www.join("t.corfs")).unwrap();
    let p = cs(&format!(
        "/vsicorfs/{{/vsicurl/{}}}/x.bin",
        srv.url("t.corfs")
    ));
    // SAFETY: valid name/mode; a 1 MiB buffer for a 1 MiB read; closed at the end.
    unsafe {
        let f = (g.open)(p.as_ptr(), c"rb".as_ptr());
        assert!(!f.is_null());
        srv.set_fault(http::Fault::Truncate);
        (g.error_reset)();
        let mut b = vec![0u8; 1 << 20];
        assert_eq!((g.seek)(f, 1 << 20, libc::SEEK_SET), 0);
        let n = (g.read)(b.as_mut_ptr().cast(), 1, b.len(), f);
        assert!(n < b.len(), "{n}");
        assert_eq!((g.ferror)(f), 1);
        let msg = last_error(g);
        assert!(msg.contains("remote read failed"), "{msg}");
        eprintln!("truncated transfer -> {n} bytes; {msg}");
        (g.close)(f);
    }
}
