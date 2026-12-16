//! The C ABI called from Rust: every function, the error codes and the edge cases
//! (NULLs, non-UTF-8 text, out-of-range reads, damaged archives, threads, large
//! directories, Japanese paths, empty files and archives, remote archives).

mod common;

use common::{BIG, build, build_collection, build_empty, c_txt, last_error, s};
use corfs::{Archive, File};
use corfs_c::*;
use std::ffi::c_char;
use std::path::Path;
use std::ptr::{null, null_mut};

fn open(path: &Path) -> *mut Archive {
    let p = path.to_str().unwrap();
    let mut a = null_mut();
    let st = unsafe { corfs_archive_open_mapped(s(p).0, s(p).1, &mut a) };
    assert_eq!(st, CORFS_OK, "{}", last_error());
    a
}

fn stat(a: *const Archive, path: &str) -> Result<(i32, u64), i32> {
    let (mut kind, mut size) = (-1, 99);
    match unsafe { corfs_stat(a, s(path).0, s(path).1, &mut kind, &mut size) } {
        CORFS_OK => Ok((kind, size)),
        e => Err(e),
    }
}

fn file(a: *const Archive, path: &str) -> Result<*mut File, i32> {
    let mut f = null_mut();
    match unsafe { corfs_file_open(a, s(path).0, s(path).1, &mut f) } {
        CORFS_OK => Ok(f),
        e => {
            assert!(f.is_null());
            Err(e)
        }
    }
}

fn read_all(f: *const File) -> Vec<u8> {
    let mut size = 0;
    assert_eq!(unsafe { corfs_file_size(f, &mut size) }, CORFS_OK);
    let mut buf = vec![0u8; size as usize];
    let mut n = 0;
    let st = unsafe { corfs_file_read_at(f, 0, buf.as_mut_ptr().cast(), buf.len(), &mut n) };
    assert_eq!(st, CORFS_OK, "{}", last_error());
    assert_eq!(n, buf.len());
    buf
}

/// The whole listing as `(kind, name, size)`.
fn list(
    a: *const Archive,
    dir: &str,
    kinds: i32,
    after: Option<(&str, i32)>,
) -> Result<Vec<(i32, String, u64)>, i32> {
    let (an, al, ak) = match after {
        Some((n, k)) => (s(n).0, s(n).1, k),
        None => (null(), 0, CORFS_KIND_NONE),
    };
    let mut it = null_mut();
    let st = unsafe { corfs_dir_open(a, s(dir).0, s(dir).1, kinds, an, al, ak, &mut it) };
    if st != CORFS_OK {
        assert!(it.is_null());
        return Err(st);
    }
    let mut out = Vec::new();
    loop {
        let (mut kind, mut name, mut len, mut size) = (-1, null::<c_char>(), 0, 0);
        let st = unsafe { corfs_dir_next(it, &mut kind, &mut name, &mut len, &mut size) };
        assert_eq!(st, CORFS_OK, "{}", last_error());
        if kind == CORFS_KIND_NONE {
            assert!(name.is_null());
            assert_eq!(len, 0);
            // Further calls stay at the end.
            let st = unsafe { corfs_dir_next(it, &mut kind, null_mut(), null_mut(), null_mut()) };
            assert_eq!((st, kind), (CORFS_OK, CORFS_KIND_NONE));
            break;
        }
        let bytes = unsafe { std::slice::from_raw_parts(name.cast::<u8>(), len + 1) };
        assert_eq!(bytes[len], 0, "names are NUL-terminated");
        out.push((
            kind,
            std::str::from_utf8(&bytes[..len]).unwrap().to_owned(),
            size,
        ));
    }
    unsafe { corfs_dir_close(it) };
    Ok(out)
}

#[test]
fn version_and_info() {
    assert_eq!(corfs_abi_version(), CORFS_ABI_VERSION);
    let tmp = tempfile::tempdir().unwrap();
    let path = build(tmp.path(), "t.corfs");
    let a = open(&path);
    let (mut files, mut size, mut ci) = (0, 0, -1);
    assert_eq!(
        unsafe { corfs_archive_info(a, &mut files, &mut size, &mut ci) },
        CORFS_OK
    );
    assert_eq!(files, BIG as u64 + 5);
    assert_eq!(size, std::fs::metadata(&path).unwrap().len());
    assert_eq!(ci, 0);
    assert_eq!(
        unsafe { corfs_archive_info(null(), null_mut(), null_mut(), null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    unsafe { corfs_archive_close(a) };
}

#[test]
fn stat_and_read() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build(tmp.path(), "t.corfs"));
    assert_eq!(stat(a, "a.txt"), Ok((CORFS_KIND_FILE, 5)));
    assert_eq!(stat(a, "empty.bin"), Ok((CORFS_KIND_FILE, 0)));
    assert_eq!(stat(a, "dir"), Ok((CORFS_KIND_DIR, 0)));
    assert_eq!(stat(a, "emptydir"), Ok((CORFS_KIND_DIR, 0)));
    assert_eq!(stat(a, ""), Ok((CORFS_KIND_DIR, 0)));
    assert_eq!(stat(a, "日本語/ファイル.txt"), Ok((CORFS_KIND_FILE, 15)));
    // Outputs are optional.
    assert_eq!(
        unsafe { corfs_stat(a, s("a.txt").0, 5, null_mut(), null_mut()) },
        CORFS_OK
    );

    let f = file(a, "dir/sub/c.txt").unwrap();
    assert_eq!(read_all(f), c_txt());
    let mut buf = [0u8; 10];
    let mut n = 99;
    // Inside, across the end, at the end, past the end, at u64::MAX.
    for (off, want) in [
        (10u64, 10usize),
        (995, 5),
        (1000, 0),
        (5000, 0),
        (u64::MAX, 0),
    ] {
        let st = unsafe { corfs_file_read_at(f, off, buf.as_mut_ptr().cast(), 10, &mut n) };
        assert_eq!((st, n), (CORFS_OK, want), "offset {off}");
        if n > 0 {
            assert_eq!(&buf[..n], &c_txt()[off as usize..off as usize + n]);
        }
    }
    // A zero-length read needs no buffer.
    let st = unsafe { corfs_file_read_at(f, 0, null_mut(), 0, &mut n) };
    assert_eq!((st, n), (CORFS_OK, 0));
    // Zero-copy.
    let (mut data, mut len) = (null(), 0);
    assert_eq!(unsafe { corfs_file_data(f, &mut data, &mut len) }, CORFS_OK);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(data, len) },
        &c_txt()[..]
    );
    // The file keeps the mapping alive after the archive handle is closed.
    unsafe { corfs_archive_close(a) };
    assert_eq!(
        unsafe { std::slice::from_raw_parts(data, len) },
        &c_txt()[..]
    );
    assert_eq!(read_all(f), c_txt());
    unsafe { corfs_file_close(f) };

    let a = open(&build(tmp.path(), "u.corfs"));
    let f = file(a, "empty.bin").unwrap();
    assert_eq!(read_all(f), b"");
    assert_eq!(unsafe { corfs_file_data(f, &mut data, &mut len) }, CORFS_OK);
    assert_eq!(len, 0);
    unsafe { corfs_file_close(f) };
    let f = file(a, "日本語/ファイル.txt").unwrap();
    assert_eq!(read_all(f), "こんにちは".as_bytes());
    unsafe { corfs_file_close(f) };
    unsafe { corfs_archive_close(a) };
}

#[test]
fn not_found_and_bad_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build(tmp.path(), "t.corfs"));

    // Set a message first, to see that "not found" clears it.
    assert_eq!(stat(null(), "a.txt"), Err(CORFS_INVALID_ARGUMENT));
    assert!(!last_error().is_empty());
    assert_eq!(stat(a, "nope"), Err(CORFS_NOT_FOUND));
    assert_eq!(last_error(), "");
    assert_eq!(stat(a, "dir/nope.txt"), Err(CORFS_NOT_FOUND));
    // Paths that cannot exist are simply not there.
    for p in ["/a.txt", "dir//b.txt", "dir/", "./a.txt", "dir/../a.txt"] {
        assert_eq!(stat(a, p), Err(CORFS_NOT_FOUND), "{p}");
    }
    // A directory is not a file, a file is not a directory.
    assert_eq!(file(a, "dir").err(), Some(CORFS_NOT_FOUND));
    assert_eq!(file(a, "").err(), Some(CORFS_NOT_FOUND));
    assert_eq!(list(a, "a.txt", CORFS_LIST_ALL, None), Err(CORFS_NOT_FOUND));
    assert_eq!(list(a, "nope", CORFS_LIST_ALL, None), Err(CORFS_NOT_FOUND));
    assert_eq!(
        list(a, "dir//x", CORFS_LIST_ALL, None),
        Err(CORFS_NOT_FOUND)
    );
    // Resuming after an empty name: the first `corfs_dir_next` says so.
    let mut it = null_mut();
    let st = unsafe {
        corfs_dir_open(
            a,
            s("").0,
            0,
            CORFS_LIST_ALL,
            s("").0,
            0,
            CORFS_KIND_FILE,
            &mut it,
        )
    };
    assert_eq!(st, CORFS_OK);
    let mut kind = -1;
    let st = unsafe { corfs_dir_next(it, &mut kind, null_mut(), null_mut(), null_mut()) };
    assert_eq!(st, CORFS_INVALID_ARGUMENT);
    unsafe { corfs_dir_close(it) };

    // Not UTF-8.
    let bad = [b'a', 0xFF];
    let st = unsafe { corfs_stat(a, bad.as_ptr().cast(), 2, null_mut(), null_mut()) };
    assert_eq!(st, CORFS_INVALID_ARGUMENT);
    assert!(last_error().contains("UTF-8"), "{}", last_error());
    let mut f = null_mut();
    let st = unsafe { corfs_file_open(a, bad.as_ptr().cast(), 2, &mut f) };
    assert_eq!(st, CORFS_INVALID_ARGUMENT);
    let mut x = null_mut();
    let st = unsafe { corfs_archive_open_mapped(bad.as_ptr().cast(), 2, &mut x) };
    assert_eq!(st, CORFS_INVALID_ARGUMENT);
    // A NUL inside a path never matches.
    assert_eq!(stat(a, "a.txt\0"), Err(CORFS_NOT_FOUND));

    // NULLs: handles, strings with a length, required outputs.
    assert_eq!(
        unsafe { corfs_stat(a, null(), 3, null_mut(), null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { corfs_file_open(a, s("a.txt").0, 5, null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { corfs_archive_open_mapped(s("x").0, 1, null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    let mut size = 0;
    assert_eq!(
        unsafe { corfs_file_size(null(), &mut size) },
        CORFS_INVALID_ARGUMENT
    );
    let mut n = 0;
    assert_eq!(
        unsafe { corfs_file_read_at(null(), 0, null_mut(), 0, &mut n) },
        CORFS_INVALID_ARGUMENT
    );
    let f = file(a, "a.txt").unwrap();
    assert_eq!(
        unsafe { corfs_file_read_at(f, 0, null_mut(), 5, &mut n) },
        CORFS_INVALID_ARGUMENT
    );
    let mut buf = [0u8; 4];
    assert_eq!(
        unsafe { corfs_file_read_at(f, 0, buf.as_mut_ptr().cast(), 4, null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { corfs_file_read_at(f, 0, buf.as_mut_ptr().cast(), usize::MAX, &mut n) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { corfs_file_data(f, null_mut(), null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
    unsafe { corfs_file_close(f) };
    assert_eq!(
        unsafe { corfs_dir_next(null_mut(), &mut 0, null_mut(), null_mut(), null_mut(),) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(list(a, "", 0, None), Err(CORFS_INVALID_ARGUMENT));
    assert_eq!(list(a, "", 4, None), Err(CORFS_INVALID_ARGUMENT));
    assert_eq!(
        list(a, "", CORFS_LIST_ALL, Some(("a.txt", 7))),
        Err(CORFS_INVALID_ARGUMENT)
    );
    // Closing NULL does nothing.
    unsafe {
        corfs_archive_close(null_mut());
        corfs_file_close(null_mut());
        corfs_dir_close(null_mut());
    }
    unsafe { corfs_archive_close(a) };
}

#[test]
fn listing() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build(tmp.path(), "t.corfs"));
    let f = |n: &str, len| (CORFS_KIND_FILE, n.to_owned(), len);
    let d = |n: &str| (CORFS_KIND_DIR, n.to_owned(), 0);
    let root = vec![
        f("a.txt", 5),
        f("empty.bin", 0),
        d("big"),
        d("dir"),
        d("emptydir"),
        d("日本語"),
    ];
    assert_eq!(list(a, "", CORFS_LIST_ALL, None).unwrap(), root);
    assert_eq!(list(a, "", CORFS_LIST_FILES, None).unwrap(), root[..2]);
    assert_eq!(list(a, "", CORFS_LIST_DIRS, None).unwrap(), root[2..]);
    assert_eq!(list(a, "emptydir", CORFS_LIST_ALL, None).unwrap(), vec![]);
    assert_eq!(
        list(a, "日本語", CORFS_LIST_ALL, None).unwrap(),
        vec![f("ファイル.txt", 15)]
    );
    // Resuming after each entry yields the rest, in the combined order.
    for (i, (kind, name, _)) in root.iter().enumerate() {
        let rest = list(a, "", CORFS_LIST_ALL, Some((name, *kind))).unwrap();
        assert_eq!(rest, root[i + 1..], "after {name}");
    }
    assert_eq!(
        list(a, "", CORFS_LIST_FILES, Some(("big", CORFS_KIND_DIR))).unwrap(),
        vec![]
    );

    // More entries than one batch: complete, in order, no duplicates.
    let big = list(a, "big", CORFS_LIST_ALL, None).unwrap();
    let want: Vec<_> = (0..BIG)
        .map(|i| f(&format!("f{i:04}.txt"), format!("{i}").len() as u64))
        .collect();
    assert_eq!(big, want);
    let rest = list(
        a,
        "big",
        CORFS_LIST_FILES,
        Some(("f1499.txt", CORFS_KIND_FILE)),
    )
    .unwrap();
    assert_eq!(rest, want[1500..]);
    unsafe { corfs_archive_close(a) };
}

#[test]
fn listing_outlives_archive_handle() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build(tmp.path(), "t.corfs"));
    let mut it = null_mut();
    let st = unsafe { corfs_dir_open(a, s("big").0, 3, CORFS_LIST_ALL, null(), 0, 0, &mut it) };
    assert_eq!(st, CORFS_OK);
    unsafe { corfs_archive_close(a) };
    let mut count = 0;
    loop {
        let mut kind = 0;
        let st = unsafe { corfs_dir_next(it, &mut kind, null_mut(), null_mut(), null_mut()) };
        assert_eq!(st, CORFS_OK);
        if kind == CORFS_KIND_NONE {
            break;
        }
        count += 1;
    }
    assert_eq!(count, BIG);
    unsafe { corfs_dir_close(it) };
}

#[test]
fn empty_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build_empty(tmp.path(), "e.corfs"));
    let mut files = 9;
    assert_eq!(
        unsafe { corfs_archive_info(a, &mut files, null_mut(), null_mut()) },
        CORFS_OK
    );
    assert_eq!(files, 0);
    assert_eq!(stat(a, ""), Ok((CORFS_KIND_DIR, 0)));
    assert_eq!(stat(a, "x"), Err(CORFS_NOT_FOUND));
    assert_eq!(list(a, "", CORFS_LIST_ALL, None).unwrap(), vec![]);
    unsafe { corfs_archive_close(a) };
}

#[test]
fn japanese_archive_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("日本語のフォルダ");
    std::fs::create_dir(&dir).unwrap();
    let a = open(&build(&dir, "アーカイブ.corfs"));
    assert_eq!(stat(a, "a.txt"), Ok((CORFS_KIND_FILE, 5)));
    unsafe { corfs_archive_close(a) };
}

fn open_err(path: &Path) -> i32 {
    let p = path.to_str().unwrap();
    let mut a = null_mut();
    let st = unsafe { corfs_archive_open_mapped(s(p).0, s(p).1, &mut a) };
    assert!(a.is_null());
    assert_ne!(st, CORFS_OK);
    assert!(!last_error().is_empty());
    st
}

#[test]
fn bad_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    assert_eq!(open_err(&t.join("missing.corfs")), CORFS_NOT_FOUND);
    assert!(last_error().contains("missing.corfs"), "{}", last_error());
    let mut a = null_mut();
    assert_eq!(
        unsafe { corfs_archive_open_mapped(null(), 0, &mut a) },
        CORFS_INVALID_ARGUMENT
    );

    let good = std::fs::read(build(t, "t.corfs")).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let p = t.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    assert_eq!(open_err(&write("empty", b"")), CORFS_CORRUPT);
    assert_eq!(open_err(&write("text", &[b'x'; 200])), CORFS_CORRUPT);
    assert_eq!(
        open_err(&write("cut", &good[..good.len() - 1])),
        CORFS_CORRUPT
    );
    let mut v = good.clone();
    v[8] = 99; // format version (spec §3), checked before the header CRC
    assert_eq!(open_err(&write("version", &v)), CORFS_UNSUPPORTED_VERSION);
    let mut v = good.clone();
    v[20] ^= 1; // inside the header: CRC mismatch
    assert_eq!(open_err(&write("crc", &v)), CORFS_CORRUPT);
    // A directory is not an archive.
    assert_ne!(open_err(t), CORFS_OK);
}

/// Damage behind the root (an index block) is found only when a lookup reaches it:
/// each call fails with an error code and no call crashes.
#[test]
fn damaged_index_block() {
    let tmp = tempfile::tempdir().unwrap();
    let path = build(tmp.path(), "t.corfs");
    let mut v = std::fs::read(&path).unwrap();
    // Index blocks follow the file data; corrupt the last stretch before the end,
    // which holds the blocks (the root is at the front).
    let n = v.len();
    for b in &mut v[n - 2000..n - 100] {
        *b ^= 0x5A;
    }
    std::fs::write(&path, &v).unwrap();
    let a = open(&path);
    let mut saw_error = false;
    for p in ["a.txt", "big/f2499.txt", "big/f0000.txt", "dir", "zzz"] {
        match stat(a, p) {
            Ok(_) | Err(CORFS_NOT_FOUND) => {}
            Err(e) => {
                assert_eq!(e, CORFS_CORRUPT, "{p}: {}", last_error());
                saw_error = true;
            }
        }
        let _ = file(a, p).map(|f| unsafe { corfs_file_close(f) });
        let _ = list(a, p, CORFS_LIST_ALL, None);
    }
    let _ = list(a, "big", CORFS_LIST_ALL, None);
    assert!(saw_error, "the damage was not noticed");
    unsafe { corfs_archive_close(a) };
}

/// Handles cross threads as plain addresses (raw pointers are not `Send`).
#[test]
fn threads_share_archive_and_file() {
    let tmp = tempfile::tempdir().unwrap();
    let a = open(&build(tmp.path(), "t.corfs"));
    let shared = file(a, "dir/sub/c.txt").unwrap();
    let (a_addr, f_addr) = (a as usize, shared as usize);
    let threads: Vec<_> = (0..8)
        .map(|t| {
            std::thread::spawn(move || {
                let a = a_addr as *const Archive;
                let shared = f_addr as *const File;
                for i in 0..200 {
                    let k = (t * 200 + i) % BIG;
                    let f = file(a, &format!("big/f{k:04}.txt")).unwrap();
                    assert_eq!(read_all(f), format!("{k}").as_bytes());
                    unsafe { corfs_file_close(f) };
                    let off = (i * 7 % 990) as u64;
                    let mut buf = [0u8; 10];
                    let mut n = 0;
                    let st = unsafe {
                        corfs_file_read_at(shared, off, buf.as_mut_ptr().cast(), 10, &mut n)
                    };
                    assert_eq!((st, n), (CORFS_OK, 10));
                    assert_eq!(&buf[..], &c_txt()[off as usize..off as usize + 10]);
                }
                // The last error is per thread.
                assert_eq!(stat(a, "nope"), Err(CORFS_NOT_FOUND));
                assert_eq!(last_error(), "");
            })
        })
        .collect();
    assert_eq!(stat(null(), "x"), Err(CORFS_INVALID_ARGUMENT));
    for t in threads {
        t.join().unwrap();
    }
    assert!(
        !last_error().is_empty(),
        "other threads left this one's error alone"
    );
    unsafe {
        corfs_file_close(shared);
        corfs_archive_close(a);
    }
}

/// `corfs_archive_open_unmapped`: the same answers as the mapped archive through
/// positioned reads, in every build (no `http` needed).
#[test]
fn unmapped_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let path = build(tmp.path(), "t.corfs");
    let p = path.to_str().unwrap();
    let mut a = null_mut();
    let st = unsafe { corfs_archive_open_unmapped(s(p).0, s(p).1, &mut a) };
    assert_eq!(st, CORFS_OK, "{}", last_error());
    let mapped = open(&path);
    let mut size = 0;
    assert_eq!(
        unsafe { corfs_archive_info(a, null_mut(), &mut size, null_mut()) },
        CORFS_OK
    );
    assert_eq!(size, std::fs::metadata(&path).unwrap().len());
    for q in [
        "a.txt",
        "empty.bin",
        "dir",
        "",
        "日本語/ファイル.txt",
        "nope",
        "big/f2499.txt",
    ] {
        assert_eq!(stat(a, q), stat(mapped, q), "{q}");
    }
    for (d, k) in [
        ("", CORFS_LIST_ALL),
        ("big", CORFS_LIST_FILES),
        ("dir", CORFS_LIST_DIRS),
    ] {
        assert_eq!(list(a, d, k, None), list(mapped, d, k, None), "{d}");
    }
    let f = file(a, "dir/sub/c.txt").unwrap();
    assert_eq!(read_all(f), c_txt());
    let mut buf = [0u8; 10];
    let mut n = 0;
    let st = unsafe { corfs_file_read_at(f, 995, buf.as_mut_ptr().cast(), 10, &mut n) };
    assert_eq!((st, n), (CORFS_OK, 5));
    assert_eq!(&buf[..5], &c_txt()[995..]);
    let (mut data, mut len) = (null(), 0);
    assert_eq!(
        unsafe { corfs_file_data(f, &mut data, &mut len) },
        CORFS_UNSUPPORTED
    );
    assert!(!last_error().is_empty());
    unsafe {
        corfs_archive_close(a);
        corfs_archive_close(mapped);
    }
    // The file keeps the archive (and its file handle) alive.
    assert_eq!(read_all(f), c_txt());

    // Truncated after open: an I/O error, not a crash.
    // Cut right after the header, well before any file data.
    let cut = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    cut.set_len(100).unwrap();
    drop(cut);
    let st = unsafe { corfs_file_read_at(f, 0, buf.as_mut_ptr().cast(), 10, &mut n) };
    assert_eq!(st, CORFS_IO_ERROR, "{}", last_error());
    unsafe { corfs_file_close(f) };

    let open_unmapped = |p: &Path| {
        let p = p.to_str().unwrap();
        let mut a = null_mut();
        let st = unsafe { corfs_archive_open_unmapped(s(p).0, s(p).1, &mut a) };
        assert!(a.is_null());
        st
    };
    assert_eq!(
        open_unmapped(&tmp.path().join("missing.corfs")),
        CORFS_NOT_FOUND
    );
    assert!(last_error().contains("missing.corfs"), "{}", last_error());
    assert_eq!(open_unmapped(&path), CORFS_CORRUPT, "length mismatch");
    assert_eq!(
        unsafe { corfs_archive_open_unmapped(null(), 0, &mut a) },
        CORFS_INVALID_ARGUMENT
    );
}

fn open_collection(path: &Path, mapped: bool) -> Result<*mut Archive, i32> {
    let p = path.to_str().unwrap();
    let mut a = null_mut();
    let st = unsafe {
        if mapped {
            corfs_collection_open_mapped(s(p).0, s(p).1, &mut a)
        } else {
            corfs_collection_open_unmapped(s(p).0, s(p).1, &mut a)
        }
    };
    if st == CORFS_OK {
        Ok(a)
    } else {
        assert!(a.is_null());
        Err(st)
    }
}

/// `corfs_collection_open_*`: the same handle type and functions; what the rows say,
/// the info of a collection, and broken collections as CORFS_CORRUPT, not NOT_FOUND.
#[test]
fn collections() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = build(tmp.path(), "t.corfs");
    let m = build_collection(tmp.path());
    let single = open(&archive);
    for mapped in [true, false] {
        let a = open_collection(&m, mapped).unwrap();
        let (mut files, mut size, mut ci) = (0, 0, -1);
        assert_eq!(
            unsafe { corfs_archive_info(a, &mut files, &mut size, &mut ci) },
            CORFS_OK
        );
        assert_eq!((files, size, ci), (CORFS_UNKNOWN, CORFS_UNKNOWN, 0));
        // Below the rows `dir` and `big`, the collection reads as the tree it came from.
        for q in [
            "dir",
            "dir/b.txt",
            "dir/sub/c.txt",
            "dir/nope",
            "big/f2499.txt",
            "",
        ] {
            assert_eq!(stat(a, q), stat(single, q), "{q}");
        }
        // What no row covers is not there.
        assert_eq!(stat(a, "a.txt"), Err(CORFS_NOT_FOUND));
        assert_eq!(stat(a, "extra"), Ok((CORFS_KIND_DIR, 0)));
        assert_eq!(stat(a, "extra/x.txt"), Ok((CORFS_KIND_FILE, 2)));
        assert_eq!(
            list(a, "big", CORFS_LIST_ALL, None),
            list(single, "big", CORFS_LIST_ALL, None)
        );
        let root: Vec<_> = ["big", "dir", "extra"]
            .map(|n| (CORFS_KIND_DIR, n.to_owned(), 0))
            .into();
        assert_eq!(list(a, "", CORFS_LIST_ALL, None).unwrap(), root);
        let after = list(a, "", CORFS_LIST_DIRS, Some(("dir", CORFS_KIND_DIR))).unwrap();
        assert_eq!(after[0].1, "extra");
        let f = file(a, "dir/sub/c.txt").unwrap();
        assert_eq!(read_all(f), c_txt());
        let (mut data, mut len) = (null(), 0);
        let st = unsafe { corfs_file_data(f, &mut data, &mut len) };
        assert_eq!(st, if mapped { CORFS_OK } else { CORFS_UNSUPPORTED });
        unsafe {
            corfs_archive_close(a);
            corfs_file_close(f);
        }
    }
    unsafe { corfs_archive_close(single) };

    // A missing archive: the rows still answer; its own paths fail as corrupt.
    std::fs::rename(
        tmp.path().join("extra.corfs"),
        tmp.path().join("gone.corfs"),
    )
    .unwrap();
    let a = open_collection(&m, true).unwrap();
    assert_eq!(stat(a, "extra"), Ok((CORFS_KIND_DIR, 0)));
    assert_eq!(stat(a, "extra/x.txt"), Err(CORFS_CORRUPT));
    assert!(last_error().contains("extra.corfs"), "{}", last_error());
    unsafe { corfs_archive_close(a) };

    let text = std::fs::read_to_string(&m).unwrap();
    let write = |name: &str, t: &str| {
        let p = tmp.path().join(name);
        std::fs::write(&p, t).unwrap();
        p
    };
    let bad = write("bad.corfs.json", &text.replace("\"rows\"", "\"row\""));
    assert_eq!(open_collection(&bad, true), Err(CORFS_CORRUPT));
    assert!(!last_error().is_empty());
    let v2 = write(
        "v2.corfs.json",
        &text.replace("\"version\": 1", "\"version\": 2"),
    );
    assert_eq!(open_collection(&v2, false), Err(CORFS_UNSUPPORTED_VERSION));
    assert_eq!(
        open_collection(&tmp.path().join("none.json"), true),
        Err(CORFS_NOT_FOUND)
    );
    let mut a = null_mut();
    assert_eq!(
        unsafe { corfs_collection_open_mapped(null(), 0, &mut a) },
        CORFS_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { corfs_collection_open_unmapped(s("x").0, 1, null_mut()) },
        CORFS_INVALID_ARGUMENT
    );
}

#[cfg(not(feature = "http"))]
#[test]
fn url_unsupported_without_http() {
    let mut a = null_mut();
    let url = "http://127.0.0.1:1/x.corfs";
    let st = unsafe { corfs_archive_open_url(s(url).0, s(url).1, &mut a) };
    assert_eq!(st, CORFS_UNSUPPORTED);
    assert!(a.is_null());
    assert!(!last_error().is_empty());
    let st = unsafe { corfs_collection_open_url(s(url).0, s(url).1, &mut a) };
    assert_eq!(st, CORFS_UNSUPPORTED);
    assert!(a.is_null());
}

#[cfg(feature = "http")]
mod remote {
    use super::*;
    use common::serve;
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;

    fn open_url(url: &str) -> Result<*mut Archive, i32> {
        let mut a = null_mut();
        match unsafe { corfs_archive_open_url(s(url).0, s(url).1, &mut a) } {
            CORFS_OK => Ok(a),
            e => {
                assert!(a.is_null());
                Err(e)
            }
        }
    }

    /// The URL entry point is wired up: what the test server returns for any path is
    /// an archive, which is not a manifest.
    #[test]
    fn collection_url_reads_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = std::fs::read(build(tmp.path(), "t.corfs")).unwrap();
        let (url, count) = serve(bytes);
        let mut a = null_mut();
        let st = unsafe { corfs_collection_open_url(s(&url).0, s(&url).1, &mut a) };
        assert_eq!(st, CORFS_CORRUPT, "{}", last_error());
        assert!(a.is_null());
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "one request for the manifest"
        );
        let st = unsafe { corfs_collection_open_url(s("ftp://x").0, 7, &mut a) };
        assert_eq!(st, CORFS_INVALID_ARGUMENT);
    }

    #[test]
    fn open_list_and_read_over_http() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = std::fs::read(build(tmp.path(), "t.corfs")).unwrap();
        let (url, count) = serve(bytes.clone());
        let a = open_url(&url).unwrap();
        let mut size = 0;
        assert_eq!(
            unsafe { corfs_archive_info(a, null_mut(), &mut size, null_mut()) },
            CORFS_OK
        );
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(stat(a, "a.txt"), Ok((CORFS_KIND_FILE, 5)));
        assert_eq!(stat(a, "nope"), Err(CORFS_NOT_FOUND));
        assert_eq!(list(a, "big", CORFS_LIST_ALL, None).unwrap().len(), BIG);
        assert_eq!(list(a, "日本語", CORFS_LIST_ALL, None).unwrap().len(), 1);

        let f = file(a, "dir/sub/c.txt").unwrap();
        assert_eq!(read_all(f), c_txt());
        let before = count.load(Ordering::SeqCst);
        let mut buf = [0u8; 10];
        let mut n = 0;
        let st = unsafe { corfs_file_read_at(f, 995, buf.as_mut_ptr().cast(), 10, &mut n) };
        assert_eq!((st, n), (CORFS_OK, 5));
        assert_eq!(&buf[..5], &c_txt()[995..]);
        assert_eq!(
            count.load(Ordering::SeqCst),
            before + 1,
            "one request per read"
        );
        // Past the end: no request.
        let st = unsafe { corfs_file_read_at(f, 1000, buf.as_mut_ptr().cast(), 10, &mut n) };
        assert_eq!((st, n), (CORFS_OK, 0));
        assert_eq!(count.load(Ordering::SeqCst), before + 1);
        // No zero-copy for remote files.
        let (mut data, mut len) = (null(), 0);
        assert_eq!(
            unsafe { corfs_file_data(f, &mut data, &mut len) },
            CORFS_UNSUPPORTED
        );
        assert!(!last_error().is_empty());
        unsafe { corfs_archive_close(a) };
        // The file still works after the archive handle is closed.
        assert_eq!(read_all(f), c_txt());
        unsafe { corfs_file_close(f) };
    }

    #[test]
    fn remote_failures() {
        assert_eq!(open_url("not a url"), Err(CORFS_INVALID_ARGUMENT));
        assert_eq!(open_url("ftp://x/y"), Err(CORFS_INVALID_ARGUMENT));
        // Nothing listens there (the port was just freed).
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/x.corfs");
        assert_eq!(open_url(&url), Err(CORFS_REMOTE_ERROR));
        assert!(!last_error().is_empty());
        // Served, but not an archive.
        let (url, _) = serve(vec![b'x'; 300]);
        assert_eq!(open_url(&url), Err(CORFS_CORRUPT));
    }
}

/// A file's zero-copy bytes stay valid after the collection closes its archive: with
/// more distinct archives than the 128 kept open by default, using 129 others closes
/// the first.
#[test]
fn file_data_outlives_a_closed_archive() {
    use corfs::collection::{DEFAULT_MAX_OPEN_ARCHIVES, Manifest, Row};
    use corfs::{WriteOptions, pack_dir};
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let n = DEFAULT_MAX_OPEN_ARCHIVES + 2;
    let pack = |i: usize, body: &[u8], name: &str| {
        let src = d.join(format!("src-{name}"));
        fs::create_dir_all(src.join(format!("r{i}"))).unwrap();
        fs::write(src.join(format!("r{i}/f")), body).unwrap();
        pack_dir(&src, &d.join(name), WriteOptions::default()).unwrap();
        let h = *corfs::Archive::open_mapped(&d.join(name))
            .unwrap()
            .header()
            .unwrap();
        Row {
            path: format!("r{i}"),
            archive: name.to_owned(),
            size: h.archive_length,
            root_crc32c: h.root.crc32c,
        }
    };
    let rows = (0..n)
        .map(|i| pack(i, format!("data of {i}").as_bytes(), &format!("r{i}.corfs")))
        .collect();
    let m = d.join("m.corfs.json");
    let text = Manifest {
        case_insensitive: false,
        rows,
    }
    .to_json();
    fs::write(&m, text).unwrap();
    let a = open_collection(&m, true).unwrap();
    let f = file(a, "r0/f").unwrap();
    let (mut data, mut len) = (null(), 0);
    assert_eq!(unsafe { corfs_file_data(f, &mut data, &mut len) }, CORFS_OK);
    for i in 1..n {
        let len = format!("data of {i}").len() as u64;
        assert_eq!(stat(a, &format!("r{i}/f")), Ok((CORFS_KIND_FILE, len)));
    }
    // Opened in order, so the collection closed r0.corfs and then r1.corfs. r1.corfs,
    // replaced now, no longer matches its row when the collection opens it again (r0
    // is not replaced: Windows does not let a mapped file be replaced).
    pack(1, b"another version", "other.corfs");
    fs::rename(d.join("other.corfs"), d.join("r1.corfs")).unwrap();
    assert_eq!(stat(a, "r1/f"), Err(CORFS_CORRUPT));
    // The file still holds the old archive: the pointer still shows its bytes.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    assert_eq!(bytes, b"data of 0");
    assert_eq!(read_all(f), b"data of 0");
    unsafe {
        corfs_archive_close(a);
        corfs_file_close(f);
    }
}
