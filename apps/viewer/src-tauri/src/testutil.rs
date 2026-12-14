//! Test archives, built with the real writer so tests see real index layouts.

use corfs::{ArchiveWriter, WriteOptions, pack_dir};
use std::path::{Path, PathBuf};

/// Packs `files` (and `empty_dirs`) into `out_dir/name` with a tiny block size, so
/// that even a small directory spans many index blocks. Goes through the file system,
/// so names differing only in case cannot be used on macOS; see [`write_entries`].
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

/// Writes the collection manifest `out_dir/name` with a row per `(path, archive)`
/// (`archive` in `out_dir`), pinned by each archive's header.
pub fn manifest(out_dir: &Path, name: &str, rows: &[(&str, &Path)], ci: bool) -> PathBuf {
    let rows: Vec<String> = rows
        .iter()
        .map(|(p, a)| {
            let archive = corfs::Archive::open_mapped(a).unwrap();
            let h = archive.header().unwrap();
            let file = a.file_name().unwrap().to_str().unwrap();
            format!(
                r#"{{"path": "{p}", "archive": "{file}", "size": {}, "root_crc32c": {}}}"#,
                h.archive_length, h.root.crc32c
            )
        })
        .collect();
    let text = format!(
        r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": {ci}, "rows": [{}]}}"#,
        rows.join(", ")
    );
    let dst = out_dir.join(name);
    std::fs::write(&dst, text).unwrap();
    dst
}

pub fn pack(out_dir: &Path, name: &str, files: &[(&str, &[u8])], ci: bool) -> PathBuf {
    pack_with(out_dir, name, files, &[], ci)
}

/// Writes an archive with `ArchiveWriter` directly: empty files at `files`, directories
/// at `dirs`, any spelling (no file system in between). Sorts the calls into the
/// writer's order (its documentation; spec §6.2 and §6.4), so callers list paths in any
/// order. A file's content is its path, so contents differ.
pub fn write_entries(
    out_dir: &Path,
    name: &str,
    files: &[&str],
    dirs: &[&str],
    case_insensitive: bool,
    block_size: usize,
) -> PathBuf {
    let fold = |s: &str| -> Vec<u8> {
        let mut b = s.as_bytes().to_vec();
        if case_insensitive {
            b.make_ascii_lowercase();
        }
        b
    };
    // Order key of each call (ArchiveWriter's "Call order").
    let mut calls: Vec<(Vec<u8>, &str, bool)> = Vec::new();
    for f in files {
        let (parent, own) = f.rsplit_once('/').map_or(("", *f), |(p, n)| (p, n));
        let mut k = fold(parent);
        if !parent.is_empty() {
            k.push(b'/');
        }
        k.push(0);
        k.extend(fold(own));
        if case_insensitive {
            k.push(0xFE);
            if own.bytes().any(|b| b.is_ascii_uppercase()) {
                k.extend_from_slice(own.as_bytes());
            }
        }
        calls.push((k, f, false));
    }
    for d in dirs {
        let mut k = fold(d);
        k.push(b'/');
        calls.push((k, d, true));
    }
    calls.sort();
    let dst = out_dir.join(name);
    let opts = WriteOptions {
        block_size,
        case_insensitive,
        ..WriteOptions::default()
    };
    let mut w = ArchiveWriter::create(&dst, opts).unwrap();
    for (_, p, is_dir) in calls {
        if is_dir {
            w.add_dir(p).unwrap();
        } else {
            w.add(p, &mut p.as_bytes()).unwrap();
        }
    }
    w.finish().unwrap();
    dst
}

/// Heap accounting for the one memory measurement (`sorted::measure_load_and_sort`):
/// the system allocator, counting live bytes and their high-water mark. Test builds only.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);

    pub struct Counting;

    // SAFETY: every call is forwarded unchanged to `System`; the counters are only
    // statistics and never affect what is returned.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                let now = LIVE.fetch_add(l.size(), Relaxed) + l.size();
                PEAK.fetch_max(now, Relaxed);
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            unsafe { System.dealloc(p, l) };
            LIVE.fetch_sub(l.size(), Relaxed);
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            let q = unsafe { System.realloc(p, l, new) };
            if !q.is_null() {
                if new >= l.size() {
                    let now = LIVE.fetch_add(new - l.size(), Relaxed) + (new - l.size());
                    PEAK.fetch_max(now, Relaxed);
                } else {
                    LIVE.fetch_sub(l.size() - new, Relaxed);
                }
            }
            q
        }
    }

    #[global_allocator]
    static A: Counting = Counting;
}

/// Live heap bytes now; the high-water mark restarts from here.
pub fn reset_peak_heap() -> usize {
    let live = heap::LIVE.load(std::sync::atomic::Ordering::Relaxed);
    heap::PEAK.store(live, std::sync::atomic::Ordering::Relaxed);
    live
}

pub fn peak_heap() -> usize {
    heap::PEAK.load(std::sync::atomic::Ordering::Relaxed)
}
