//! Test archives, built with the real writer so tests see real index layouts.

use corfs::{WriteOptions, pack_dir};
use std::path::{Path, PathBuf};

/// Packs `files` (and `empty_dirs`) into `out_dir/name` with a tiny block size, so
/// that even a small directory spans many index blocks.
pub fn pack_with(
    out_dir: &Path,
    name: &str,
    files: &[(&str, &[u8])],
    empty_dirs: &[&str],
    case_insensitive: bool,
) -> PathBuf {
    let src = tempfile::tempdir().unwrap();
    for (p, data) in files {
        let p = src.path().join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
    for d in empty_dirs {
        std::fs::create_dir_all(src.path().join(d)).unwrap();
    }
    let dst = out_dir.join(name);
    let opts = WriteOptions {
        block_size: 256,
        case_insensitive,
        ..WriteOptions::default()
    };
    pack_dir(src.path(), &dst, opts).unwrap();
    dst
}

pub fn pack(out_dir: &Path, name: &str, files: &[(&str, &[u8])], ci: bool) -> PathBuf {
    pack_with(out_dir, name, files, &[], ci)
}
