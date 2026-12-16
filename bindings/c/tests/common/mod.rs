//! Shared by the tests: the test archive, string arguments, the last error, a small
//! HTTP server, and compiling C / C++ programs against the library.
#![allow(dead_code)]

use corfs::{WriteOptions, pack_dir};
use std::ffi::{CStr, c_char};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Files in a big directory: more than one batch of `corfs_dir_next` (1024).
pub const BIG: usize = 2500;

/// Builds the test tree under `root/src` and packs it to `root/<name>`.
///
/// ```text
/// a.txt "hello" · empty.bin "" · dir/b.txt "bee" · dir/sub/c.txt (1000 bytes)
/// 日本語/ファイル.txt "こんにちは" · emptydir/ · big/f0000.txt .. (BIG files)
/// ```
pub fn build(root: &Path, name: &str) -> PathBuf {
    let src = root.join("src");
    let w = |p: &str, data: &[u8]| {
        let p = src.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    };
    w("a.txt", b"hello");
    w("empty.bin", b"");
    w("dir/b.txt", b"bee");
    w("dir/sub/c.txt", &c_txt());
    w("日本語/ファイル.txt", "こんにちは".as_bytes());
    fs::create_dir_all(src.join("emptydir")).unwrap();
    for i in 0..BIG {
        w(&format!("big/f{i:04}.txt"), format!("{i}").as_bytes());
    }
    let dst = root.join(name);
    pack_dir(&src, &dst, WriteOptions::default()).unwrap();
    dst
}

/// A collection of three rows that do not overlap, with its manifest written to
/// `root/c.corfs.json`; returns the manifest's path. Rows `big` and `dir` both name
/// `part.corfs`, which holds those two directories of the tree [`build`] makes (and
/// nothing else, as an archive of a collection must), and row `extra` names
/// `extra.corfs`, which holds `extra/x.txt` = "xx".
pub fn build_collection(root: &Path) -> PathBuf {
    let part = root.join("part-src");
    let w = |p: &str, data: &[u8]| {
        let p = part.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    };
    w("dir/b.txt", b"bee");
    w("dir/sub/c.txt", &c_txt());
    for i in 0..BIG {
        w(&format!("big/f{i:04}.txt"), format!("{i}").as_bytes());
    }
    pack_dir(&part, &root.join("part.corfs"), WriteOptions::default()).unwrap();
    let src = root.join("extra-src/extra");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("x.txt"), b"xx").unwrap();
    pack_dir(
        &root.join("extra-src"),
        &root.join("extra.corfs"),
        WriteOptions::default(),
    )
    .unwrap();
    let row = |path: &str, archive: &str| {
        let a = corfs::Archive::open_mapped(&root.join(archive)).unwrap();
        let h = a.header().unwrap();
        format!(
            r#"{{"path": "{path}", "archive": "{archive}", "size": {}, "root_crc32c": {}}}"#,
            h.archive_length, h.root.crc32c
        )
    };
    let text = format!(
        r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [{}, {}, {}]}}"#,
        row("big", "part.corfs"),
        row("dir", "part.corfs"),
        row("extra", "extra.corfs")
    );
    let m = root.join("c.corfs.json");
    fs::write(&m, text).unwrap();
    m
}

pub fn c_txt() -> Vec<u8> {
    (0..1000u32).map(|i| (i % 251) as u8).collect()
}

/// An empty archive at `root/<name>`.
pub fn build_empty(root: &Path, name: &str) -> PathBuf {
    let src = root.join("empty-src");
    fs::create_dir_all(&src).unwrap();
    let dst = root.join(name);
    pack_dir(&src, &dst, WriteOptions::default()).unwrap();
    dst
}

/// `(ptr, len)` of a Rust string, as the C ABI takes it.
pub fn s(text: &str) -> (*const c_char, usize) {
    (text.as_ptr().cast(), text.len())
}

pub fn last_error() -> String {
    // SAFETY: corfs_last_error never returns NULL and the text is NUL-terminated.
    unsafe { CStr::from_ptr(corfs_c::corfs_last_error()) }
        .to_str()
        .unwrap()
        .to_owned()
}

/// A minimal HTTP/1.1 server for one object with `Range` support (200 with all of it
/// without `Range`), one request per connection. Counts requests.
pub fn serve(data: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/t.corfs", listener.local_addr().unwrap());
    let data = Arc::new(data);
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            c.fetch_add(1, Ordering::SeqCst);
            let data = data.clone();
            std::thread::spawn(move || respond(stream, &data));
        }
    });
    (url, count)
}

fn respond(stream: TcpStream, data: &[u8]) {
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut range = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_owned());
            }
        }
    }
    let total = data.len() as u64;
    let mut w = stream;
    // A plain GET (a collection manifest's) is answered whole, as any server does.
    if range.is_none() {
        let head =
            format!("HTTP/1.1 200 X\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
        let _ = w.write_all(head.as_bytes());
        let _ = w.write_all(data);
        return;
    }
    let parsed = range.as_deref().and_then(|r| {
        let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?))
    });
    let Some((start, end)) = parsed.filter(|&(a, b)| a <= b && a < total) else {
        let head = format!(
            "HTTP/1.1 416 X\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = w.write_all(head.as_bytes());
        return;
    };
    let end = end.min(total - 1);
    let body = &data[start as usize..=end as usize];
    let head = format!(
        "HTTP/1.1 206 X\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = w.write_all(head.as_bytes());
    let _ = w.write_all(body);
}

/// The language a test program is compiled as.
#[derive(Clone, Copy)]
pub enum Std {
    C99,
    Cpp17,
    Cpp20,
}

const LIB: &str = "corfs_c";

/// Compiles `src` with the system compiler (`cc` finds it, including MSVC's cl.exe and
/// its environment) as `std`, with `bindings/c/include` and `includes` on the include
/// path, links it to the shared library cargo built for this run (copied into `dir`,
/// where the program then finds it), and returns the program's path.
pub fn compile(dir: &Path, src: &Path, std: Std, includes: &[PathBuf]) -> PathBuf {
    let lib = copy_library(dir);
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut includes = includes.to_vec();
    includes.push(manifest.join("include"));
    let stem = src.file_stem().unwrap().to_str().unwrap();
    let exe = dir.join(if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_owned()
    });
    let cpp = !matches!(std, Std::C99);

    let target = env!("CORFS_C_TARGET");
    let tool = cc::Build::new()
        .target(target)
        .host(target)
        .opt_level(0)
        .debug(false)
        .cargo_metadata(false)
        .cpp(cpp)
        .try_get_compiler()
        .expect("no C/C++ compiler found");
    let mut cmd = tool.to_command();
    // MSVC writes its object file to the current directory.
    cmd.current_dir(dir);
    if tool.is_like_msvc() {
        cmd.args(["/nologo", "/W4"]);
        for i in &includes {
            cmd.arg(format!("/I{}", i.display()));
        }
        cmd.args(match std {
            Std::C99 => &["/TC", "/std:c11"][..],
            Std::Cpp17 => &["/TP", "/std:c++17", "/EHsc"],
            Std::Cpp20 => &["/TP", "/std:c++20", "/EHsc"],
        });
        cmd.arg(src);
        cmd.arg(format!("/Fe{}", exe.display()));
        // The import library of corfs_c.dll; the DLL itself sits next to the program.
        cmd.arg("/link").arg(&lib.import);
    } else {
        cmd.args(["-Wall", "-Wextra", "-pedantic", "-Werror"]);
        cmd.arg(match std {
            Std::C99 => "-std=c99",
            Std::Cpp17 => "-std=c++17",
            Std::Cpp20 => "-std=c++20",
        });
        // std::thread with glibc older than 2.34 needs libpthread linked explicitly.
        // Only on Linux: elsewhere the flag is unused and -Werror would reject it.
        if cpp && cfg!(target_os = "linux") {
            cmd.arg("-pthread");
        }
        for i in &includes {
            cmd.arg("-I").arg(i);
        }
        cmd.args(["-x", if cpp { "c++" } else { "c" }]).arg(src);
        cmd.arg("-L").arg(dir).arg(format!("-l{LIB}"));
        cmd.arg(format!("-Wl,-rpath,{}", dir.display()));
        cmd.arg("-o").arg(&exe);
    }
    let out = cmd.output().expect("cannot run the compiler");
    assert!(
        out.status.success(),
        // Not `{cmd:?}`: that would print the whole environment `cc` passes on.
        "compiling {} failed: {:?} {:?}\n{}{}",
        src.display(),
        cmd.get_program(),
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    exe
}

struct Library {
    /// What `/link` takes on Windows (`corfs_c.dll.lib`); unused elsewhere.
    import: PathBuf,
}

/// Copies the shared library cargo built for this run (and on Windows its import
/// library) into `dir`, where the program is linked and run.
fn copy_library(dir: &Path) -> Library {
    let shared = format!(
        "{}{LIB}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    fs::copy(built(&shared), dir.join(&shared)).unwrap();
    let import = dir.join(format!("{LIB}.dll.lib"));
    if cfg!(windows) {
        fs::copy(built(&format!("{LIB}.dll.lib")), &import).unwrap();
    }
    Library { import }
}

/// The newest file `name` that cargo produced for this run. `cargo test` builds the
/// library as a dependency of the tests into its build directory (target/<profile>/deps,
/// or target/<profile>/build/corfs-c/<hash>/out with newer cargo) without copying it
/// up, so every candidate is looked at; one older than the sources is refused.
fn built(name: &str) -> PathBuf {
    let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    let exe = std::env::current_exe().unwrap();
    let mut found = Vec::new();
    for d in exe.ancestors() {
        found.push(d.join(name));
        found.push(d.join("deps").join(name));
        if let Ok(rd) = fs::read_dir(d.join("build").join("corfs-c")) {
            found.extend(rd.flatten().map(|e| e.path().join("out").join(name)));
        }
    }
    let newest = found
        .into_iter()
        .filter_map(|p| Some((mtime(&p)?, p)))
        .max()
        .unwrap_or_else(|| panic!("{name} not found above {}", exe.display()));
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    assert!(
        mtime(&src).is_some_and(|t| t <= newest.0),
        "{} is older than {}",
        newest.1.display(),
        src.display()
    );
    newest.1
}
