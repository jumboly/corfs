//! `remote::FileSource`: an archive file read with positioned reads instead of a
//! mapping (for network file systems). It must answer exactly like the mapped archive,
//! and turn a missing, truncated or damaged file into an error.

mod common;

use common::{Src, Tree, blocks, dirs, pack, random_tree, swap_case};
use corfs::remote::{FileSource, RangeSource, RemoteOptions};
use corfs::{Archive, Error, FormatError, Kind, Result, Stat};
use std::fs;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

fn open_unmapped(path: &Path) -> Result<Archive> {
    Archive::open_unmapped(path)
}

/// As [`open_unmapped`], but the first read takes the header only. The test archives
/// are smaller than the default first read and would be held whole from the open on,
/// so that nothing after it would read the file.
fn open_fetching(path: &Path) -> Archive {
    let opts = RemoteOptions {
        open_prefix_bytes: 64,
        ..RemoteOptions::default()
    };
    Archive::open_remote(FileSource::open(path).unwrap(), opts).unwrap()
}

/// Every listing of `dir` through `list`, both kinds and each kind alone.
fn listings(a: &Archive, dir: &str) -> Vec<Vec<(String, Stat)>> {
    [None, Some(Kind::File), Some(Kind::Dir)]
        .into_iter()
        .map(|kinds| {
            let mut out = Vec::new();
            let flow = a
                .list(dir, kinds, None, |name, s| {
                    out.push((name.to_owned(), s));
                    ControlFlow::<()>::Continue(())
                })
                .unwrap();
            assert!(flow.is_continue());
            out
        })
        .collect()
}

fn assert_agrees(t: &Tree, case_insensitive: bool) {
    // Small blocks, so that lookups spread over many index blocks.
    let p = pack(t, case_insensitive, 256);
    let mapped = &p.archive;
    let a = open_unmapped(&p.path).unwrap();
    assert!(mapped.can_scan() && !a.can_scan());
    assert_eq!(a.header(), mapped.header());
    assert_eq!(a.block_count().unwrap(), mapped.block_count().unwrap());
    for (path, data) in t {
        let mut asked = vec![path.clone()];
        if case_insensitive {
            asked.push(swap_case(path));
        }
        for q in &asked {
            assert_eq!(a.stat(q).unwrap(), mapped.stat(q).unwrap(), "{q}");
            assert_eq!(a.stored_path(q).unwrap(), mapped.stored_path(q).unwrap());
            assert_eq!(a.get(q).unwrap(), mapped.get(q).unwrap(), "{q}");
            let Some(data) = data else { continue };
            let (lf, rf) = (
                mapped.open_file(q).unwrap().unwrap(),
                a.open_file(q).unwrap().unwrap(),
            );
            assert_eq!(rf.len(), data.len() as u64);
            assert_eq!(rf.as_bytes(), None, "no bytes in memory");
            let n = data.len() as u64;
            for off in [0, 1, n / 2, n.saturating_sub(1), n, n + 1] {
                let (mut lb, mut rb) = ([0u8; 13], [0u8; 13]);
                let k = lf.read_at(off, &mut lb).unwrap();
                assert_eq!(rf.read_at(off, &mut rb).unwrap(), k, "{q} at {off}");
                assert_eq!(lb[..k], rb[..k], "{q} at {off}");
            }
        }
    }
    for d in dirs(t) {
        assert_eq!(a.read_dir(&d).unwrap(), mapped.read_dir(&d).unwrap(), "{d}");
        assert_eq!(listings(&a, &d), listings(mapped, &d), "{d}");
    }
    for q in ["nope", "a/nope", "Deep/d0/x", "日本語/x"] {
        assert_eq!(a.stat(q).unwrap(), mapped.stat(q).unwrap(), "{q}");
        assert!(a.get(q).unwrap().is_none());
    }
}

#[test]
fn agrees_with_the_mapped_archive() {
    for seed in 0..4 {
        assert_agrees(&random_tree(seed), false);
    }
}

#[test]
fn agrees_with_the_mapped_archive_case_insensitive() {
    for seed in 0..4 {
        assert_agrees(&random_tree(seed), true);
    }
}

#[test]
fn missing_and_truncated_files_fail_to_open() {
    let p = pack(&random_tree(7), false, 256);
    let missing = p.tmp.path().join("missing.corfs");
    match open_unmapped(&missing) {
        Err(Error::Io(e)) => {
            assert_eq!(e.kind(), ErrorKind::NotFound);
            assert!(e.to_string().contains("missing.corfs"), "{e}");
        }
        r => panic!("{:?}", r.map(drop)),
    }
    let good = fs::read(&p.path).unwrap();
    let cut = p.tmp.path().join("cut.corfs");
    for len in [0, 10, good.len() / 2, good.len() - 1] {
        fs::write(&cut, &good[..len]).unwrap();
        assert!(
            matches!(open_unmapped(&cut), Err(Error::Format(_))),
            "cut to {len}"
        );
    }
    // Longer than the header says is as wrong as shorter.
    let mut long = good.clone();
    long.push(0);
    fs::write(&cut, &long).unwrap();
    assert!(matches!(open_unmapped(&cut), Err(Error::Format(_))));
}

/// Overwrites bytes of `path` in place, as another process could while it is open.
fn overwrite(path: &Path, at: u64, f: impl Fn(u8) -> u8) {
    let mut b = [0u8];
    let data = fs::read(path).unwrap();
    b[0] = f(data[at as usize]);
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&b).unwrap();
}

fn file_extent(a: &Archive, path: &str) -> corfs::Extent {
    match a.stat(path).unwrap() {
        Some(Stat::File(e)) => e,
        s => panic!("{path}: {s:?}"),
    }
}

/// Damage made after open is caught where a CRC is checked: an index block when it is
/// fetched, file data in `get`. A truncation is an I/O error, not a crash.
#[test]
fn damage_after_open_is_an_error() {
    let p = pack(&random_tree(3), false, 256);
    // Windows refuses to shorten or rewrite a file that is mapped, which is not what
    // this test is about: only the unmapped archives may stay open.
    let common::Packed {
        tmp: _tmp,
        path: file,
        archive,
        ..
    } = p;
    drop(archive);
    let bytes = fs::read(&file).unwrap();

    // An archive that the open read whole answers from what it read: later damage to
    // the file is not seen (this one is smaller than the default first read).
    let whole = open_unmapped(&file).unwrap();

    // Index blocks, before anything has fetched them: every one is damaged, so the
    // first lookup that needs one fails.
    let a = open_fetching(&file);
    for (_, block) in blocks(&bytes) {
        overwrite(&file, block.offset + block.length / 2, |b| b ^ 1);
    }
    match a.stat("Deep/d0") {
        Err(Error::Corrupt { cause, .. }) => assert_eq!(cause, FormatError::ChecksumMismatch),
        r => panic!("{r:?}"),
    }
    assert_eq!(whole.stat("Deep/d0").unwrap(), Some(Stat::Dir));
    fs::write(&file, &bytes).unwrap();

    // File data: `get` checks the CRC; a partial read does not (as for any remote
    // archive).
    let a = open_fetching(&file);
    let (path, data) = random_tree(3)
        .into_iter()
        .find_map(|(k, v)| v.filter(|d| d.len() > 4).map(|d| (k, d)))
        .unwrap();
    let e = file_extent(&a, &path);
    overwrite(&file, e.offset + 2, |b| b ^ 0x40);
    match a.get(&path) {
        Err(Error::Corrupt { at, cause }) => {
            assert_eq!(at, path);
            assert_eq!(cause, FormatError::ChecksumMismatch);
        }
        r => panic!("{:?}", r.map(|d| d.map(|d| d.len()))),
    }
    let f = a.open_file(&path).unwrap().unwrap();
    let mut buf = [0u8; 2];
    f.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, data[..2]);

    // Truncated after open: reads past the new end fail with an I/O error.
    let cut = fs::OpenOptions::new().write(true).open(&file).unwrap();
    cut.set_len(e.offset).unwrap();
    drop(cut);
    match a.get(&path) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), ErrorKind::UnexpectedEof, "{err}"),
        r => panic!("{:?}", r.map(|d| d.map(|d| d.len()))),
    }
    assert!(matches!(f.read_at(0, &mut buf), Err(Error::Io(_))));
}

/// One flipped bit in a 1-byte file, read every way: which reads check the file's
/// CRC-32C and which do not (the table in docs/design.md 5). The reads that do not are
/// the contract, not gaps: see the comments at each.
#[test]
fn file_crc_check_by_way_of_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("good.corfs");
    let mut w = corfs::ArchiveWriter::create(&good, corfs::WriteOptions::default()).unwrap();
    w.add("f", &mut &b"0"[..]).unwrap();
    w.finish().unwrap();
    let mut bytes = fs::read(&good).unwrap();
    let e = file_extent(&Archive::open_mapped(&good).unwrap(), "f");
    bytes[e.offset as usize] ^= 1; // b'0' -> b'1'
    let bad = tmp.path().join("bad.corfs");
    fs::write(&bad, &bytes).unwrap();
    let is_crc_error = |r: Result<_>| {
        matches!(
            r,
            Err(Error::Corrupt {
                cause: FormatError::ChecksumMismatch,
                ..
            })
        )
    };
    let whole_read = |a: &Archive| {
        let f = a.open_file("f").unwrap().unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(f.read_at(0, &mut buf).unwrap(), 1);
        buf
    };

    // Mapped: `get` is a slice of the mapping, and hashing every read would undo the
    // zero copy; whole-archive checks are `verify`'s job.
    let mapped = Archive::open_mapped(&bad).unwrap();
    assert_eq!(mapped.get("f").unwrap().as_deref(), Some(&b"1"[..]));
    assert!(is_crc_error(mapped.verify()));

    // Positioned reads, held whole from the open or fetched, and an in-memory range
    // source: `get` and `get_many` check, as the bytes are copied anyway.
    for a in [
        open_unmapped(&bad).unwrap(),
        open_fetching(&bad),
        Src::new(bytes.clone()).open(),
    ] {
        assert!(is_crc_error(a.get("f").map(drop)));
        assert!(is_crc_error(a.get_many(&["f"]).map(drop)));
    }

    // `File::read_at` never checks, even when one call reads the whole file: it is the
    // API for reading parts, where there is nothing to check a part against, and
    // whether a call happens to cover the whole file is left to `get`.
    for a in [&mapped, &open_unmapped(&bad).unwrap(), &open_fetching(&bad)] {
        assert_eq!(whole_read(a), *b"1");
    }
}

#[test]
fn threads_share_one_handle() {
    let t = random_tree(11);
    let p = pack(&t, false, 256);
    let a = open_unmapped(&p.path).unwrap();
    let files: Arc<Vec<(String, Vec<u8>)>> = Arc::new(
        t.iter()
            .filter_map(|(k, v)| v.clone().map(|d| (k.clone(), d)))
            .collect(),
    );
    let (big, big_data) = files.iter().max_by_key(|(_, d)| d.len()).unwrap().clone();
    let shared = Arc::new(a.open_file(&big).unwrap().unwrap());
    std::thread::scope(|s| {
        for i in 0..8 {
            let (a, files, shared, big_data) =
                (a.clone(), files.clone(), shared.clone(), &big_data);
            s.spawn(move || {
                for j in 0..200 {
                    let (path, data) = &files[(i * 31 + j) % files.len()];
                    assert_eq!(a.get(path).unwrap().as_deref(), Some(data.as_slice()));
                    let off = (i + j) % big_data.len().max(1);
                    let mut buf = [0u8; 5];
                    let n = shared.read_at(off as u64, &mut buf).unwrap();
                    assert_eq!(buf[..n], big_data[off..off + n]);
                }
            });
        }
    });
}

#[test]
fn whole_archive_operations_are_unsupported() {
    let p = pack(&random_tree(5), false, 256);
    let a = open_unmapped(&p.path).unwrap();
    let unsupported = |r: Result<()>| assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
    unsupported(a.entries().map(drop));
    unsupported(a.verify());
    let out = p.tmp.path().join("out");
    unsupported(corfs::extract(&a, &out).map(drop));
    assert!(!out.exists());
    let diff = corfs::diff::diff(&p.archive, &a, false, |_| ControlFlow::<()>::Continue(()));
    unsupported(diff.map(drop));
}

/// Counts reads, to fix how many an open, a lookup and a `get` cost (the same as
/// any range source: the file is read like a remote object).
struct Counted(FileSource, Arc<AtomicU64>);

impl RangeSource for Counted {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.read_range(offset, len)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.read_prefix(max_len)
    }

    fn total_len(&self) -> Option<u64> {
        self.0.total_len()
    }
}

#[test]
fn read_counts() {
    let t = random_tree(9);
    let p = pack(&t, false, 256);
    let reads = Arc::new(AtomicU64::new(0));
    let src = Counted(FileSource::open(&p.path).unwrap(), reads.clone());
    let len = fs::metadata(&p.path).unwrap().len();
    assert_eq!(src.total_len(), Some(len));
    let n = || reads.swap(0, Ordering::SeqCst);
    let (path, data) = t
        .iter()
        .find_map(|(k, v)| v.as_ref().filter(|d| !d.is_empty()).map(|d| (k, d)))
        .unwrap();
    // Smaller than the first read: one read in all, the open's.
    assert!(len < RemoteOptions::default().open_prefix_bytes);
    let a = Archive::open_remote(src, RemoteOptions::default()).unwrap();
    assert_eq!(a.get(path).unwrap().as_deref(), Some(data.as_slice()));
    assert_eq!(n(), 1, "open + get of an archive read whole");

    // A first read of the header and the front root only: then blocks and data are read.
    let root_end = a.header().unwrap().root.end().unwrap();
    let opts = RemoteOptions {
        open_prefix_bytes: root_end,
        ..RemoteOptions::default()
    };
    let src = Counted(FileSource::open(&p.path).unwrap(), reads.clone());
    let a = Archive::open_remote(src, opts).unwrap();
    assert_eq!(n(), 1, "open");
    a.stat(path).unwrap().unwrap();
    assert_eq!(n(), 1, "cold lookup: one index block");
    a.stat(path).unwrap().unwrap();
    assert_eq!(n(), 0, "warm lookup: cached block");
    assert_eq!(a.get(path).unwrap().as_deref(), Some(data.as_slice()));
    assert_eq!(n(), 1, "get with a cached block: the data only");
}
