//! Compiles the C++ wrapper's test program (bindings/cpp/tests/wrapper.cpp) against
//! bindings/cpp/include/corfs.hpp as C++17 and as C++20 (where the std::span accessors
//! appear) with the system compiler, links it to this run's shared library, and runs
//! it on local archives and on archives served over HTTP (with URL support).

mod common;

use common::Std;
use corfs::{WriteOptions, pack_dir};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;

#[test]
fn cpp17_wrapper() {
    run(Std::Cpp17, "span 0");
}

#[test]
fn cpp20_wrapper() {
    run(Std::Cpp20, "span 1");
}

fn run(std: Std, span: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    archives(dir);
    let cpp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cpp");
    let exe = common::compile(
        dir,
        &cpp.join("tests/wrapper.cpp"),
        std,
        &[cpp.join("include")],
    );

    let (url, served) = common::serve(fs::read(dir.join("test.corfs")).unwrap());
    let (large_url, large_served) = common::serve(fs::read(dir.join("large.corfs")).unwrap());
    // Relative archive paths: argv is not UTF-8 on Windows (the ANSI code page).
    let out = Command::new(&exe)
        .args([&url, &large_url])
        .current_dir(dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(
        out.status.success() && stdout.ends_with("ok\n"),
        "wrapper failed:\n{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.lines().any(|l| l == span), "{stdout}");

    // `common::compile` takes the newest shared library in the build directory, and
    // cargo keeps the default build's copy (with URL support) newest even during a
    // `--no-default-features` run, so only the URL-enabled case can be required here.
    // The build without URLs is checked in-process by api.rs.
    let http = cfg!(feature = "http");
    let remote = stdout.lines().any(|l| l == "remote 1");
    assert!(
        remote || !http,
        "the shared library linked lacks URL support (a stale library from a \
         --no-default-features build? `cargo clean -p corfs-c`):\n{stdout}"
    );
    if remote {
        // Unbuffered, reading lines.txt byte by byte alone would take 14 requests and
        // large.bin 200,000. Buffered, large.bin needs about 4 refills for the full
        // pass plus one per far seek and the direct 150,000-byte read.
        let n = served.load(Ordering::SeqCst);
        assert!(n < 100, "{n} requests for test.corfs");
        let n = large_served.load(Ordering::SeqCst);
        assert!(n < 30, "{n} requests for large.corfs");
    }
}

/// In `dir`: test.corfs (the common tree plus lines.txt), a copy under a Japanese
/// name, a collection over parts of the common tree (c.corfs.json), large.corfs (one
/// file larger than the stream buffer), and corrupt.corfs.
fn archives(dir: &Path) {
    // The common tree (written by `build`, which also packs it as it is) with one more
    // file for the stream tests.
    common::build(dir, "base.corfs");
    fs::write(dir.join("src/lines.txt"), "one\ntwo\nthree\n").unwrap();
    let test = dir.join("test.corfs");
    pack_dir(&dir.join("src"), &test, WriteOptions::default()).unwrap();
    fs::copy(&test, dir.join("日本語.corfs")).unwrap();
    common::build_collection(dir);

    let large = dir.join("large-src");
    fs::create_dir_all(&large).unwrap();
    let bytes: Vec<u8> = (0..200_000u32).map(|i| ((i * 7) % 253) as u8).collect();
    fs::write(large.join("large.bin"), bytes).unwrap();
    pack_dir(&large, &dir.join("large.corfs"), WriteOptions::default()).unwrap();

    fs::write(dir.join("corrupt.corfs"), [b'x'; 200]).unwrap();
}
