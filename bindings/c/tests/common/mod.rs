//! Shared by the tests: the test archive, string arguments, and the last error.
#![allow(dead_code)]

use corfs::{WriteOptions, pack_dir};
use std::ffi::{CStr, c_char};
use std::fs;
use std::path::{Path, PathBuf};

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
