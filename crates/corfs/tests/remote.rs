//! A remote `Archive` (`Archive::open_remote`) against an in-memory `RangeSource` with a request log and fault hooks.

use corfs::remote::{RangeSource, RemoteErrorKind, RemoteOptions};
use corfs::{Archive, ArchiveWriter, Error, Result, Stat, WriteOptions};
use corfs_core::{Header, Kind, Table, decode_key, entry_key};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

/// What `Archive::open_remote` asks for first.
const PREFIX: u64 = 64 << 10;

#[derive(Default)]
struct Mem {
    data: Vec<u8>,
    log: Mutex<Vec<(u64, u64)>>,
    /// The next request at each of these offsets fails.
    fail_once: Mutex<HashSet<u64>>,
    delay: Duration,
    /// Breaks the `RangeSource` contract by returning one byte too many.
    overlong: bool,
    /// What `total_len` reports.
    total: Option<u64>,
    /// When not 0, the first request of an open returns at most this many bytes (see
    /// `capped`).
    cap: AtomicU64,
    /// When set, about one request in four fails (pseudo-randomly) and requests
    /// yield the CPU first, so that loads and evictions interleave.
    flaky: AtomicBool,
    requests: AtomicU64,
}

/// The kind of a `fail_once` failure: one that the library itself never makes, so that a
/// test seeing it knows that the source's own kind came through.
const INJECTED: RemoteErrorKind = RemoteErrorKind::Denied;

fn remote_err(kind: RemoteErrorKind, message: &str) -> Error {
    Error::Remote {
        kind,
        message: message.into(),
    }
}

/// The kind of a remote error.
fn kind_of<T>(r: Result<T>) -> RemoteErrorKind {
    match r {
        Err(Error::Remote { kind, .. }) => kind,
        Err(e) => panic!("expected Error::Remote, got {e:?}"),
        Ok(_) => panic!("expected Error::Remote, got success"),
    }
}

#[derive(Clone)]
struct Src(Arc<Mem>);

impl RangeSource for Src {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        assert!(len > 0, "zero-length range requested");
        self.serve(offset, len, len)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        // Logged as requested, so that tests see how much `open` asked for.
        let cap = self.0.cap.load(Ordering::Relaxed);
        let max_len = if cap == 0 { max_len } else { max_len.min(cap) };
        self.serve(0, max_len.min(self.0.data.len() as u64), max_len)
    }

    fn total_len(&self) -> Option<u64> {
        // A capped prefix is shorter than the object, so the length must be known for
        // it not to be taken for the whole object.
        let capped = self.0.cap.load(Ordering::Relaxed) != 0;
        self.0
            .total
            .or_else(|| capped.then_some(self.0.data.len() as u64))
    }
}

impl Src {
    /// `len` bytes at `offset`, logged as `(offset, logged)`, with the faults applied.
    fn serve(&self, offset: u64, len: u64, logged: u64) -> Result<Vec<u8>> {
        self.0.log.lock().unwrap().push((offset, logged));
        std::thread::sleep(self.0.delay);
        if self.0.flaky.load(Ordering::Relaxed) {
            std::thread::yield_now();
            let n = self.0.requests.fetch_add(1, Ordering::Relaxed);
            if n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 62 == 0 {
                return Err(remote_err(
                    RemoteErrorKind::Other,
                    "injected random failure",
                ));
            }
        }
        if self.0.fail_once.lock().unwrap().remove(&offset) {
            return Err(remote_err(INJECTED, "injected failure"));
        }
        let end = offset.checked_add(len).unwrap() + u64::from(self.0.overlong);
        let r = usize::try_from(offset).unwrap()..usize::try_from(end).unwrap();
        self.0
            .data
            .get(r)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| remote_err(RemoteErrorKind::Other, "out of range"))
    }

    fn new(data: Vec<u8>) -> Src {
        Src(Arc::new(Mem {
            data,
            ..Default::default()
        }))
    }

    fn take_log(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut *self.0.log.lock().unwrap())
    }
}

type Model = BTreeMap<String, Vec<u8>>;

fn model() -> Model {
    let mut m = Model::new();
    for i in 0..60u32 {
        let dir = ["", "a/", "a/b/", "c/", "日本/"][i as usize % 5];
        // Every 7th file is empty, so some blocks hold an empty file.
        let len = if i % 7 == 0 {
            0
        } else {
            (i * 13 % 90) as usize + 1
        };
        let data = (0..len).map(|j| (i as usize * 31 + j) as u8).collect();
        m.insert(format!("{dir}f{i:02}"), data);
    }
    m
}

struct Fixture {
    _tmp: tempfile::TempDir,
    bytes: Vec<u8>,
    local: Archive,
    model: Model,
    header: Header,
    /// `(first key, offset, length)` of every index block.
    blocks: Vec<(Vec<u8>, u64, u64)>,
}

/// Writes `model` in the writer's order (entry-key order, spec §6.2).
fn write(path: &std::path::Path, block_size: usize, model: &Model) {
    write_opts(
        path,
        WriteOptions {
            block_size,
            ..Default::default()
        },
        model,
    );
}

fn write_opts(path: &std::path::Path, opts: WriteOptions, model: &Model) {
    let mut w = ArchiveWriter::create(path, opts).unwrap();
    let mut files: Vec<_> = model.iter().collect();
    // The writer's order: keys of the paths as stored (folded when case is ignored).
    let ci = opts.case_insensitive;
    files.sort_by_key(|(p, _)| {
        let p = if ci {
            p.to_ascii_lowercase()
        } else {
            p.to_string()
        };
        entry_key(Kind::File, p.as_bytes())
    });
    for (p, d) in files {
        w.add(p, &mut d.as_slice()).unwrap();
    }
    w.finish().unwrap();
}

fn fixture() -> Fixture {
    fixture_with(0)
}

fn fixture_with(root_reserve: u64) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let model = model();
    let opts = WriteOptions {
        block_size: 64,
        root_reserve,
        ..Default::default()
    };
    write_opts(&path, opts, &model);
    let bytes = std::fs::read(&path).unwrap();
    let header = Header::parse(&bytes).unwrap();
    let r = &header.root;
    let root = Table::parse(&bytes[r.offset as usize..(r.offset + r.length) as usize]).unwrap();
    let mut blocks = Vec::new();
    let mut c = root.cursor(0).unwrap();
    while let Some((k, e)) = c.next().unwrap() {
        blocks.push((k.to_vec(), e.offset, e.length));
    }
    assert!(blocks.len() >= 10, "want many small blocks");
    Fixture {
        local: Archive::open_mapped(&path).unwrap(),
        _tmp: tmp,
        bytes,
        model,
        header,
        blocks,
    }
}

impl Fixture {
    /// The block holding file `path`.
    fn block_of(&self, path: &str) -> usize {
        let key = entry_key(Kind::File, path.as_bytes());
        self.blocks.iter().rposition(|(k, ..)| *k <= key).unwrap()
    }

    fn block_requests(&self, log: &[(u64, u64)], b: usize) -> usize {
        let (_, o, l) = self.blocks[b];
        log.iter().filter(|&&r| r == (o, l)).count()
    }

    fn dirs(&self) -> BTreeSet<String> {
        let mut d = BTreeSet::from([String::new()]);
        for p in self.model.keys() {
            let mut at = 0;
            while let Some(i) = p[at..].find('/') {
                d.insert(p[..at + i].to_owned());
                at += i + 1;
            }
        }
        d
    }
}

/// The source, with the first request of an open returning at most `cap` bytes. The
/// archives of these tests are smaller than that request (64 KiB), so they would
/// arrive whole at open and nothing would be fetched afterwards (see
/// `a_whole_archive_in_the_prefix_is_reused`); most tests here are about what is
/// fetched, and how. A real source returns the whole prefix asked for; this one bends
/// that on purpose, in a way the reader accepts because the length is known.
fn capped(src: &Src, cap: u64) -> Src {
    src.0.cap.store(cap, Ordering::Relaxed);
    src.clone()
}

/// The first request of an open reaches the 64-byte header only.
fn header_only(src: &Src) -> Src {
    capped(src, 64)
}

fn open(src: &Src) -> Archive {
    Archive::open_remote(header_only(src), RemoteOptions::default()).unwrap()
}

#[test]
fn agrees_with_local_archive() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let a = open(&src);
    assert_eq!(a.file_count(), f.model.len() as u64);
    assert_eq!(a.block_count(), f.blocks.len());
    for (p, d) in &f.model {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(d.as_slice()), "{p}");
        assert_eq!(a.stat(p).unwrap(), f.local.stat(p).unwrap(), "{p}");
        let mut file = a.open_file(p).unwrap().unwrap();
        assert_eq!(file.len(), d.len() as u64);
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(&got, d, "{p}");
    }
    for d in f.dirs() {
        assert_eq!(a.stat(&d).unwrap(), Some(Stat::Dir), "{d}");
        assert_eq!(
            a.read_dir(&d).unwrap(),
            f.local.read_dir(&d).unwrap(),
            "{d}"
        );
    }
    for p in ["", "zz", "a/b/c", "a/f0", "f", "日", "a/b/f01/x", "0", "~"] {
        assert_eq!(
            a.get(p).unwrap().is_some(),
            f.local.get(p).unwrap().is_some()
        );
        assert_eq!(a.stat(p).unwrap(), f.local.stat(p).unwrap(), "{p}");
        if !p.is_empty() {
            assert_eq!(a.read_dir(p).unwrap(), f.local.read_dir(p).unwrap(), "{p}");
        }
    }
    assert!(a.open_file("missing").unwrap().is_none());
    assert!(a.read_dir("/bad").is_err());
}

#[test]
fn remote_file_read_seek() {
    let f = fixture();
    let a = open(&Src::new(f.bytes.clone()));
    let (p, d) = f.model.iter().max_by_key(|(_, d)| d.len()).unwrap();
    let mut file = a.open_file(p).unwrap().unwrap();
    let n = d.len() as u64;
    assert_eq!(file.seek(SeekFrom::End(-3)).unwrap(), n - 3);
    let mut buf = [0u8; 10];
    assert_eq!(file.read(&mut buf).unwrap(), 3);
    assert_eq!(&buf[..3], &d[d.len() - 3..]);
    assert_eq!(file.read(&mut buf).unwrap(), 0);
    file.seek(SeekFrom::Start(2)).unwrap();
    file.seek(SeekFrom::Current(3)).unwrap();
    file.read_exact(&mut buf[..4]).unwrap();
    assert_eq!(&buf[..4], &d[5..9]);
    assert!(file.seek(SeekFrom::Current(-100)).is_err());
    file.seek(SeekFrom::Start(n + 10)).unwrap();
    assert_eq!(file.read(&mut buf).unwrap(), 0);
    assert_eq!(file.read_at(1, &mut buf).unwrap(), 10);
    assert_eq!(&buf, &d[1..11]);
    assert_eq!(file.read_at(n - 2, &mut buf).unwrap(), 2);
    assert_eq!(file.read_at(n, &mut buf).unwrap(), 0);
    assert_eq!(file.read_at(u64::MAX, &mut buf).unwrap(), 0);
}

/// One `File` type for both backends: `read_at` agrees, only a local file has bytes
/// in memory.
#[test]
fn file_read_at_agrees_local_and_remote() {
    let f = fixture();
    let remote = open(&Src::new(f.bytes.clone()));
    assert!(f.local.is_mapped() && !remote.is_mapped());
    for (p, d) in &f.model {
        let lf = f.local.open_file(p).unwrap().unwrap();
        let rf = remote.open_file(p).unwrap().unwrap();
        assert_eq!(lf.as_bytes(), Some(d.as_slice()), "{p}");
        assert_eq!(rf.as_bytes(), None, "{p}");
        for off in [0, 1, d.len() as u64 / 2, d.len() as u64, d.len() as u64 + 1] {
            let (mut lb, mut rb) = ([0u8; 7], [0u8; 7]);
            let n = lf.read_at(off, &mut lb).unwrap();
            assert_eq!(rf.read_at(off, &mut rb).unwrap(), n, "{p} at {off}");
            assert_eq!(lb[..n], rb[..n], "{p} at {off}");
        }
    }
}

/// Whole-archive scans need a local archive: a remote one fails with `Unsupported`
/// before anything is fetched beyond the open or written to disk.
#[test]
fn whole_archive_scans_are_unsupported_remotely() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let a = open(&src);
    src.take_log();
    let unsupported = |r: Result<()>| assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
    unsupported(a.entries().map(drop));
    unsupported(a.entries_in("").map(drop));
    unsupported(a.entries_in("a").map(drop));
    unsupported(a.verify());
    unsupported(a.verify_with_progress(|_| std::ops::ControlFlow::Continue(())));
    let out = f._tmp.path().join("out");
    unsupported(corfs::extract(&a, &out).map(drop));
    assert!(!out.exists(), "extract must fail before creating out_dir");
    unsupported(corfs::extract_dir(&a, "", &out).map(drop));
    assert!(!out.exists());
    let diff = |old: &Archive, new: &Archive| {
        corfs::diff::diff(old, new, false, |_| {
            std::ops::ControlFlow::<()>::Continue(())
        })
        .map(drop)
    };
    unsupported(diff(&a, &f.local));
    unsupported(diff(&f.local, &a));
    // The only lookup made, `extract`'s of the root directory, needs no request.
    assert_eq!(src.take_log(), []);
}

#[test]
fn request_counts() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let a = open(&src);
    // The header, then the root at the end (the open's own counts, with the default
    // prefix, are in `open_requests_by_root_position`).
    let r = f.header.root;
    assert_eq!(src.take_log(), vec![(0, 64), (r.offset, r.length)]);

    // Pick a non-empty file and an empty file in different blocks.
    let (file, _) = f.model.iter().find(|(_, d)| !d.is_empty()).unwrap();
    let fb = f.block_of(file);
    let (empty, _) = f
        .model
        .iter()
        .find(|(p, d)| d.is_empty() && f.block_of(p) != fb)
        .unwrap();

    a.get(file).unwrap().unwrap();
    let log = src.take_log();
    assert_eq!(log.len(), 2, "cold file: block + data");
    assert_eq!(f.block_requests(&log, fb), 1);
    a.get(file).unwrap().unwrap();
    assert_eq!(src.take_log().len(), 1, "warm file: data only");
    a.open_file(file).unwrap().unwrap();
    assert_eq!(src.take_log().len(), 0, "open_file of a warm file");

    assert_eq!(a.get(empty).unwrap().as_deref(), Some(&[][..]));
    assert_eq!(src.take_log().len(), 1, "cold empty file: block only");
    assert_eq!(a.get(empty).unwrap().as_deref(), Some(&[][..]));
    assert_eq!(src.take_log().len(), 0, "warm empty file: nothing");

    // Missing path: one block at most.
    assert!(a.get("a/b/zzz").unwrap().is_none());
    assert!(src.take_log().len() <= 1);

    let fresh = open(&src);
    src.take_log();
    for d in ["a", "a/b", "c", "日本"] {
        assert_eq!(fresh.stat(d).unwrap(), Some(Stat::Dir));
        assert!(
            src.take_log().len() <= 2,
            "stat of a directory: at most two blocks"
        );
    }

    // stat-then-open of a cold file: the stat's block fetch is the one the read needs.
    let fresh = open(&src);
    src.take_log();
    assert!(matches!(
        fresh.stat(file).unwrap().map(kl),
        Some((Kind::File, _))
    ));
    assert_eq!(src.take_log().len(), 1, "stat of a cold file: one block");
    fresh.get(file).unwrap().unwrap();
    assert_eq!(src.take_log().len(), 1, "then the read: data only");

    let fresh = open(&src);
    src.take_log();
    let first = fresh.read_dir("").unwrap();
    assert!(!src.take_log().is_empty());
    assert_eq!(fresh.read_dir("").unwrap(), first);
    assert_eq!(
        src.take_log(),
        vec![],
        "repeated read_dir is served from the cache"
    );
}

/// Looks up block `b`'s first key, which touches just that block (no data request):
/// `stat` for a directory entry, `open_file` for a file. Returns its fetch count.
fn touch_with(a: &Archive, src: &Src, f: &Fixture, b: usize) -> usize {
    src.take_log();
    let d = decode_key(&f.blocks[b].0, false, b"").unwrap();
    let kind = d.kind;
    let path = String::from_utf8([d.parent, d.name.as_bytes()].concat()).unwrap();
    match kind {
        Kind::Dir => assert_eq!(a.stat(&path).unwrap(), Some(Stat::Dir)),
        Kind::File => assert!(a.open_file(&path).unwrap().is_some()),
    }
    f.block_requests(&src.take_log(), b)
}

#[test]
fn cache_is_bounded_lru() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    // The two largest blocks exactly fill the cache; any third one forces an eviction.
    let mut by_len: Vec<usize> = (0..f.blocks.len()).collect();
    by_len.sort_by_key(|&b| std::cmp::Reverse(f.blocks[b].2));
    let (x, y, z) = (by_len[0], by_len[1], by_len[2]);
    let cap = (f.blocks[x].2 + f.blocks[y].2) as usize;
    let a = Archive::open_remote(
        header_only(&src),
        RemoteOptions {
            block_cache_bytes: cap,
            ..RemoteOptions::default()
        },
    )
    .unwrap();
    let touch = |b: usize| touch_with(&a, &src, &f, b);
    assert_eq!(touch(x), 1);
    assert_eq!(touch(y), 1);
    assert_eq!(touch(x), 0);
    assert_eq!(touch(z), 1); // evicts y, the least recently used
    assert_eq!(touch(x), 0);
    assert_eq!(touch(z), 0);
    assert_eq!(touch(y), 1); // evicts x (z was used after x)
    assert_eq!(touch(z), 0);
    assert_eq!(touch(x), 1);

    // A zero-byte cache still works; it just fetches every time.
    let a = Archive::open_remote(
        header_only(&src),
        RemoteOptions {
            block_cache_bytes: 0,
            ..RemoteOptions::default()
        },
    )
    .unwrap();
    for _ in 0..3 {
        assert_eq!(touch_with(&a, &src, &f, x), 1);
    }
}

#[test]
fn concurrent_cold_lookups_fetch_the_block_once() {
    let f = fixture();
    let src = Src(Arc::new(Mem {
        data: f.bytes.clone(),
        delay: Duration::from_millis(30),
        ..Default::default()
    }));
    let a = open(&src);
    src.take_log();
    // The block with the most files, all looked up at once.
    let b = (0..f.blocks.len())
        .max_by_key(|&b| f.model.keys().filter(|p| f.block_of(p) == b).count())
        .unwrap();
    let paths: Vec<String> = f
        .model
        .keys()
        .filter(|p| f.block_of(p) == b)
        .cloned()
        .collect();
    assert!(paths.len() >= 2);
    let n = 8;
    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let (a, barrier) = (a.clone(), barrier.clone());
            let p = paths[i % paths.len()].clone();
            std::thread::spawn(move || {
                barrier.wait();
                a.get(&p).unwrap().unwrap().into_owned()
            })
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), f.model[&paths[i % paths.len()]]);
    }
    assert_eq!(f.block_requests(&src.take_log(), b), 1);
}

#[test]
fn failed_block_fetch_is_retried_not_cached() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let a = open(&src);
    let (p, d) = f.model.iter().find(|(_, d)| !d.is_empty()).unwrap();
    let b = f.block_of(p);
    src.take_log();
    src.0.fail_once.lock().unwrap().insert(f.blocks[b].1);
    assert_eq!(kind_of(a.get(p)), INJECTED);
    assert_eq!(f.block_requests(&src.take_log(), b), 1);
    assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]));
    assert_eq!(f.block_requests(&src.take_log(), b), 1, "fetched again");
    assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]));
    assert_eq!(f.block_requests(&src.take_log(), b), 0, "now cached");
}

/// Opening passes the source's kind on as `get` and `get_many` do (tested with their
/// retries): for its first request and for a root that needs a second one.
#[test]
fn open_keeps_the_kind_of_the_source() {
    let f = fixture();
    for offset in [0, f.header.root.offset] {
        let src = Src::new(f.bytes.clone());
        // Only the header arrives first, so the root is fetched on its own.
        src.0.cap.store(64, Ordering::Relaxed);
        src.0.fail_once.lock().unwrap().insert(offset);
        let r = Archive::open_remote(src, RemoteOptions::default());
        assert_eq!(kind_of(r), INJECTED, "{offset}");
    }
}

#[test]
fn waiters_of_a_failed_fetch_do_not_hang() {
    let f = fixture();
    let src = Src(Arc::new(Mem {
        data: f.bytes.clone(),
        delay: Duration::from_millis(30),
        ..Default::default()
    }));
    let a = open(&src);
    let (p, d) = f.model.iter().find(|(_, d)| !d.is_empty()).unwrap();
    src.0
        .fail_once
        .lock()
        .unwrap()
        .insert(f.blocks[f.block_of(p)].1);
    let n = 6;
    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let (a, barrier, p) = (a.clone(), barrier.clone(), p.clone());
            std::thread::spawn(move || {
                barrier.wait();
                a.get(&p).map(|d| d.map(Cow::into_owned))
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    // Exactly one load failed; the waiters retried it themselves.
    assert_eq!(results.iter().filter(|r| r.is_err()).count(), 1);
    for r in results.into_iter().flatten() {
        assert_eq!(r.as_deref(), Some(&d[..]));
    }
}

#[test]
fn root_size_limit_and_contract_violations() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let opts = RemoteOptions {
        max_root_bytes: f.header.root.length - 1,
        ..Default::default()
    };
    assert_eq!(
        kind_of(Archive::open_remote(src.clone(), opts)),
        RemoteErrorKind::Other
    );
    assert_eq!(
        src.take_log(),
        vec![(0, PREFIX)],
        "nothing after the prefix"
    );

    let liar = Src(Arc::new(Mem {
        data: f.bytes.clone(),
        overlong: true,
        ..Default::default()
    }));
    assert_eq!(
        kind_of(Archive::open_remote(liar, RemoteOptions::default())),
        RemoteErrorKind::Other
    );

    // Truncated object: the header promises more than exists.
    let short = Src::new(f.bytes[..f.bytes.len() - 1].to_vec());
    assert!(Archive::open_remote(short, RemoteOptions::default()).is_err());
    assert!(Archive::open_remote(Src::new(vec![0; 10]), RemoteOptions::default()).is_err());
}

/// Flips every single byte of the served archive in turn: each operation must
/// return an error or the correct answer, never panic, and `get` never wrong data.
/// With the root at the front, the unused rest of its reservation is referenced by
/// nothing, so flips there (and only there) go unnoticed by design.
#[test]
fn single_byte_corruption_is_never_silent() {
    for reserve in [0, 1024] {
        let f = fixture_with(reserve);
        let r = f.header.root;
        let unreferenced = if reserve > 0 {
            assert_eq!(r.offset, 64, "the root fits the reservation");
            64 + r.length as usize..64 + reserve as usize
        } else {
            assert_eq!(r.offset + r.length, f.bytes.len() as u64, "root at the end");
            0..0
        };
        let dirs = f.dirs();
        let expected_dirs: BTreeMap<&String, _> = dirs
            .iter()
            .map(|d| (d, f.local.read_dir(d).unwrap()))
            .collect();
        // The default prefix holds the whole archive, so reads are served from the
        // bytes the open received; with the header only, they are fetched.
        for (i, fetch) in (0..f.bytes.len()).flat_map(|i| [(i, false), (i, true)]) {
            let mut bytes = f.bytes.clone();
            bytes[i] ^= 0xA5;
            let mut seen = false;
            let src = Src::new(bytes);
            let src = if fetch { header_only(&src) } else { src };
            match Archive::open_remote(src, RemoteOptions::default()) {
                Err(_) => seen = true,
                Ok(a) => {
                    for (p, d) in &f.model {
                        match a.get(p) {
                            Ok(got) => assert_eq!(got.as_deref(), Some(&d[..]), "byte {i}, {p}"),
                            Err(_) => seen = true,
                        }
                    }
                    for (d, want) in &expected_dirs {
                        match a.read_dir(d) {
                            Ok(got) => assert_eq!(&got, want, "byte {i}, dir {d}"),
                            Err(_) => seen = true,
                        }
                    }
                }
            }
            assert_eq!(
                seen,
                !unreferenced.contains(&i),
                "reserve {reserve}, byte {i} (unreferenced: {unreferenced:?})"
            );
        }
    }
}

/// Many threads, a cache that holds only about two blocks, and random fetch failures:
/// every answer is an error or correct, and nothing deadlocks (single-flight waiters
/// must be woken whether a load succeeds or fails). A watchdog turns a hang into a
/// loud failure instead of a stuck CI job.
#[test]
fn stress_tiny_cache_with_random_failures() {
    let f = Arc::new(fixture());
    let src = Src::new(f.bytes.clone());
    let biggest = f.blocks.iter().map(|b| b.2).max().unwrap() as usize;
    let a = Archive::open_remote(
        header_only(&src),
        RemoteOptions {
            block_cache_bytes: 2 * biggest,
            ..RemoteOptions::default()
        },
    )
    .unwrap();
    src.0.flaky.store(true, Ordering::Relaxed);
    let dirs: Vec<(String, Vec<corfs::DirEntry>)> = f
        .dirs()
        .into_iter()
        .map(|d| {
            let want = f.local.read_dir(&d).unwrap();
            (d, want)
        })
        .collect();
    let dirs = Arc::new(dirs);
    let deadline = Instant::now() + Duration::from_millis(1500);
    let (tx, rx) = std::sync::mpsc::channel();
    let threads = 8;
    for t in 0..threads {
        let (a, f, dirs, tx) = (a.clone(), Arc::clone(&f), Arc::clone(&dirs), tx.clone());
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let keys: Vec<&String> = f.model.keys().collect();
                let mut x = t as u64 * 7919 + 1;
                let mut next = |n: usize| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x % n as u64) as usize
                };
                let (mut ok, mut err) = (0u64, 0u64);
                let mut tally = |good: bool| if good { ok += 1 } else { err += 1 };
                while Instant::now() < deadline {
                    let p = keys[next(keys.len())];
                    let want = &f.model[p];
                    match next(5) {
                        0 => match a.get(p) {
                            Ok(got) => {
                                assert_eq!(got.as_deref(), Some(&want[..]), "{p}");
                                tally(true);
                            }
                            Err(_) => tally(false),
                        },
                        1 => match a.stat(p) {
                            Ok(m) => {
                                assert_eq!(m, f.local.stat(p).unwrap(), "{p}");
                                tally(true);
                            }
                            Err(_) => tally(false),
                        },
                        2 => {
                            let (d, want) = &dirs[next(dirs.len())];
                            match a.read_dir(d) {
                                Ok(got) => {
                                    assert_eq!(&got, want, "{d}");
                                    tally(true);
                                }
                                Err(_) => tally(false),
                            }
                        }
                        3 => match a.open_file(p) {
                            Ok(file) => {
                                let file = file.unwrap();
                                let at = next(want.len() + 1);
                                let mut buf = vec![0u8; want.len() - at];
                                match file.read_at(at as u64, &mut buf) {
                                    Ok(n) => {
                                        assert_eq!(&buf[..n], &want[at..at + n], "{p}@{at}");
                                        tally(true);
                                    }
                                    Err(_) => tally(false),
                                }
                            }
                            Err(_) => tally(false),
                        },
                        _ => match a.get(&format!("{p}~")) {
                            Ok(got) => {
                                assert_eq!(got, None);
                                tally(true);
                            }
                            Err(_) => tally(false),
                        },
                    }
                }
                (ok, err)
            }));
            let _ = tx.send(r.map_err(|_| format!("worker {t} panicked")));
        });
    }
    drop(tx);
    let (mut ok, mut err) = (0, 0);
    for _ in 0..threads {
        let r = rx.recv_timeout(Duration::from_secs(60)).expect(
            "a worker did not finish within 60 s: deadlock or lost wake-up in the block cache",
        );
        let (o, e) = r.unwrap();
        ok += o;
        err += e;
    }
    // Both outcomes must actually have happened for the test to mean anything.
    assert!(ok > 1000 && err > 100, "ok {ok}, err {err}");
}

/// Listing a directory reads only the blocks that hold its listing: its subdirectories'
/// subtrees lie between its files and its directory entries and are never fetched.
#[test]
fn read_dir_fetches_only_the_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let subdirs = 300;
    let mut model = Model::new();
    for i in 0..subdirs {
        for j in 0..50 {
            model.insert(format!("p/s{i:03}/f{j:02}"), vec![]);
        }
    }
    model.insert("p/top".into(), b"t".to_vec());
    // ~25 bytes per entry: one subdirectory's 50 files span more than a block, while
    // a block holds ~35 directory entries.
    write(&path, 1024, &model);
    let bytes = std::fs::read(&path).unwrap();
    let src = Src::new(bytes);
    let a = open(&src);
    src.take_log();
    let list = a.read_dir("p").unwrap();
    assert_eq!(list.len(), subdirs + 1);
    assert_eq!(list[0].name, "top");
    let fetched = src.take_log().len();
    // The 301 entries need ~10 blocks; one extra each for the two scans' start blocks.
    assert!(
        fetched <= 14,
        "read_dir fetched {fetched} blocks for {subdirs} subdirectories"
    );
    assert!(a.block_count() > subdirs, "{} blocks", a.block_count());
    eprintln!(
        "read_dir of {subdirs} subdirectories: {fetched} of {} blocks",
        a.block_count()
    );
    // Paging with `after` continues from the given entry.
    let mut names = Vec::new();
    let flow = a.list("p", None, Some(("s149", Kind::Dir)), |n, _| {
        names.push(n.to_owned());
        if names.len() == 2 {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    assert!(flow.unwrap().is_break());
    assert_eq!(names, ["s150", "s151"]);
    // After a file, the rest of the files come first, then every directory.
    let mut n = 0;
    let flow = a.list("p", None, Some(("top", Kind::File)), |_, m| {
        assert_eq!(m, Stat::Dir);
        n += 1;
        std::ops::ControlFlow::<()>::Continue(())
    });
    assert!(flow.unwrap().is_continue());
    assert_eq!(n, subdirs);
}

/// A listing whose first entry lies in the block before the first root key with the
/// prefix (spec §5): in the golden fixture, `n/00`..`n/09` end the block whose root key
/// is `\0a.txt`, and the first root key under `n/` + `0x00` is `n/10`. Starting at that
/// root key, as the unique-match search of §6.4 may, would drop ten files.
#[test]
fn listing_starts_in_the_block_before_the_matching_root_key() {
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1.corfs"),
    )
    .unwrap();
    let header = Header::parse(&bytes).unwrap();
    let r = &header.root;
    let root = Table::parse(&bytes[r.offset as usize..(r.offset + r.length) as usize]).unwrap();
    let mut blocks = Vec::new();
    let mut c = root.cursor(0).unwrap();
    while let Some((k, e)) = c.next().unwrap() {
        blocks.push((k.to_vec(), (e.offset, e.length)));
    }
    let prefix = b"n/\0";
    let j = blocks
        .iter()
        .position(|(k, _)| k.starts_with(prefix))
        .unwrap();
    // The situation this test is about: the root key is past `n/00`, and the block
    // before it holds `n/00`.
    assert_eq!(blocks[j].0, b"n/\x0010");
    assert!(j > 0 && blocks[j - 1].0.as_slice() < b"n/\x0000".as_slice());

    let want: Vec<String> = (0..40).map(|i| format!("{i:02}")).collect();
    let local = tempfile::tempdir().unwrap();
    let path = local.path().join("v1.corfs");
    std::fs::write(&path, &bytes).unwrap();
    let mapped = Archive::open_mapped(&path).unwrap();
    let names: Vec<String> = mapped
        .read_dir("n")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, want);

    // Remotely, with the first request reaching only the header, so that the blocks
    // the listing reads are visible as requests.
    let src = Src::new(bytes);
    let a = Archive::open_remote(header_only(&src), RemoteOptions::default()).unwrap();
    src.take_log();
    let mut names = Vec::new();
    let flow = a.list("n", Some(Kind::File), None, |n, _| {
        names.push(n.to_owned());
        std::ops::ControlFlow::<()>::Continue(())
    });
    assert!(flow.unwrap().is_continue());
    assert_eq!(names, want);
    let log = src.take_log();
    assert!(log.contains(&blocks[j - 1].1), "{log:?}");
    assert!(log.contains(&blocks[j].1), "{log:?}");
}

/// The issue's case: one entry per block, `A`, `a`, `b/f`, `c/f`. Listing `b` reads the
/// block where its range starts and the one holding `b/f`; the next block's root key
/// (`c/f`'s) is past the range, so that block is not fetched to find it out.
#[test]
fn listing_ends_without_the_block_past_the_range() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let model: Model = ["A", "a", "b/f", "c/f"]
        .into_iter()
        .map(|p| (p.to_owned(), p.as_bytes().to_vec()))
        .collect();
    write(&path, 1, &model);
    let src = Src::new(std::fs::read(&path).unwrap());
    // Only the header in the first request, so that every block read is a request.
    let a = Archive::open_remote(header_only(&src), RemoteOptions::default()).unwrap();
    src.take_log();
    let mut names = Vec::new();
    let flow = a.list("b", Some(Kind::File), None, |n, _| {
        names.push(n.to_owned());
        std::ops::ControlFlow::<()>::Continue(())
    });
    assert!(flow.unwrap().is_continue());
    assert_eq!(names, ["f"]);
    // Was 3 (the block before, `b/f`'s and `c/f`'s).
    assert_eq!(src.take_log().len(), 2);
}

/// An archive that the open's first request returns whole is read from those bytes:
/// `open` + `get` is one request instead of three (prefix, index block, data), and
/// every later read needs none. The checks are those of fetched bytes, so damage in
/// what the server sent is still found. One byte more than the prefix and the reads
/// are fetched as before.
#[test]
fn a_whole_archive_in_the_prefix_is_reused() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let model: Model = [("a.txt", &b"hello!\n"[..]), ("d/b", b"bb"), ("d/e/c", b"")]
        .into_iter()
        .map(|(p, d)| (p.to_owned(), d.to_vec()))
        .collect();
    write(&path, 64 << 10, &model);
    let bytes = std::fs::read(&path).unwrap();
    let len = bytes.len() as u64;

    let src = Src::new(bytes.clone());
    let a = Archive::open_remote(src.clone(), RemoteOptions::default()).unwrap();
    assert_eq!(a.get("a.txt").unwrap().as_deref(), Some(&b"hello!\n"[..]));
    assert_eq!(src.take_log(), vec![(0, PREFIX)], "open + get: one request");
    let all: Vec<&str> = model.keys().map(String::as_str).collect();
    let got = a.get_many(&all).unwrap();
    assert!(
        got.iter()
            .zip(model.values())
            .all(|(g, d)| g.as_deref() == Some(&d[..]))
    );
    assert_eq!(
        a.read_dir("d").unwrap(),
        [("b", false), ("e", true)].map(|(n, dir)| {
            corfs::DirEntry {
                name: n.into(),
                stat: if dir {
                    Stat::Dir
                } else {
                    a.stat("d/b").unwrap().unwrap()
                },
            }
        })
    );
    let f = a.open_file("d/b").unwrap().unwrap();
    let mut buf = [0u8; 2];
    assert_eq!(f.read_at(0, &mut buf).unwrap(), 2);
    assert_eq!(&buf, b"bb");
    assert_eq!(src.take_log(), vec![], "nothing more is fetched");

    // The same with the prefix exactly the archive's length; one byte less and the
    // block and the data are fetched again (block + data for a cold `get`).
    for (prefix, gets) in [(len, 0), (len - 1, 2)] {
        let src = Src::new(bytes.clone());
        let a = Archive::open_remote(capped(&src, prefix), RemoteOptions::default()).unwrap();
        src.take_log();
        assert_eq!(a.get("d/b").unwrap().as_deref(), Some(&b"bb"[..]));
        assert_eq!(src.take_log().len(), gets, "prefix {prefix} of {len}");
    }

    // Damage in the served bytes: a file's data, then its index block.
    let ext = extents_of(&path);
    let block = {
        let h = Header::parse(&bytes).unwrap();
        let r = h.root;
        let root = Table::parse(&bytes[r.offset as usize..(r.offset + r.length) as usize]).unwrap();
        root.extent(0).unwrap()
    };
    for (at, what) in [
        (ext["d/b"].offset, "d/b"),
        (block.offset + 30, "index block 0"),
    ] {
        let mut bad = bytes.clone();
        bad[at as usize] ^= 1;
        let a = Archive::open_remote(Src::new(bad), RemoteOptions::default()).unwrap();
        match a.get("d/b") {
            Err(Error::Corrupt { at, cause }) => {
                assert_eq!(at, what);
                assert_eq!(cause, corfs_core::Error::ChecksumMismatch);
            }
            r => panic!("{what}: {r:?}"),
        }
        assert!(a.get_many(&["d/b"]).is_err(), "{what}");
    }
}

#[test]
fn open_rejects_a_length_mismatch_with_the_source() {
    let f = fixture();
    let n = f.bytes.len() as u64;
    for (total, ok) in [
        (None, true),
        (Some(n), true),
        (Some(n + 1), false),
        (Some(n - 1), false),
    ] {
        let src = Src(Arc::new(Mem {
            data: f.bytes.clone(),
            total,
            ..Default::default()
        }));
        let r = Archive::open_remote(src, RemoteOptions::default());
        assert_eq!(r.is_ok(), ok, "{total:?}");
    }
}

/// The archive at `path`, its header, and where its first file's data starts.
fn layout(path: &std::path::Path) -> (Vec<u8>, Header, u64) {
    let bytes = std::fs::read(path).unwrap();
    let header = Header::parse(&bytes).unwrap();
    let local = Archive::open_mapped(path).unwrap();
    local.verify().unwrap();
    let mut e = local.entries().unwrap();
    let mut data_start = u64::MAX;
    while let Some(entry) = e.next().unwrap() {
        if let corfs::Entry::File { extent, .. } = entry {
            data_start = data_start.min(extent.offset);
        }
    }
    (bytes, header, data_start)
}

/// Opens `bytes` remotely, checks every file of `model` and returns the open's requests.
fn open_log(bytes: &[u8], model: &Model) -> Vec<(u64, u64)> {
    let src = Src::new(bytes.to_vec());
    let a = Archive::open_remote(src.clone(), RemoteOptions::default()).unwrap();
    let log = src.take_log();
    for (p, d) in model {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]), "{p}");
    }
    log
}

fn write_tree(root: &std::path::Path, model: &Model) {
    for (p, d) in model {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, d).unwrap();
    }
}

/// `open` costs one request when the root is at the front and inside the first 64 KiB,
/// two otherwise, and the second one asks only for what the first did not cover.
#[test]
fn open_requests_by_root_position() {
    let tmp = tempfile::tempdir().unwrap();
    let at = |name: &str| tmp.path().join(name);
    // Larger than the prefix, so a root at the end is outside it.
    let mut big = model();
    big.insert("big.bin".into(), (0..200_000u32).map(|i| i as u8).collect());

    // `pack_dir` reserves room for the root: front, one request of at most 64 KiB.
    write_tree(&at("big"), &big);
    corfs::pack_dir(&at("big"), &at("packed.corfs"), WriteOptions::default()).unwrap();
    let (bytes, h, data_start) = layout(&at("packed.corfs"));
    assert!(bytes.len() as u64 > PREFIX);
    assert_eq!(h.root.offset, 64, "root right after the header");
    assert!(
        data_start > 64 + h.root.length,
        "data after the reservation"
    );
    assert!(
        bytes[(64 + h.root.length) as usize..data_start as usize]
            .iter()
            .all(|&b| b == 0)
    );
    assert_eq!(open_log(&bytes, &big), vec![(0, PREFIX)]);

    // The raw writer's default: no reservation, root at the end, two requests.
    write_opts(&at("end.corfs"), WriteOptions::default(), &big);
    let (bytes, h, data_start) = layout(&at("end.corfs"));
    assert_eq!(data_start, 64);
    assert_eq!(h.root.offset + h.root.length, bytes.len() as u64);
    assert_eq!(
        open_log(&bytes, &big),
        vec![(0, PREFIX), (h.root.offset, h.root.length)]
    );

    // Long, unshared names and one entry per block: the root outgrows `pack_dir`'s
    // estimate, falls back to the end, and the reservation stays unused zeros.
    let mut long = Model::new();
    for i in 0..200u32 {
        long.insert(format!("{i:03}{}", "n".repeat(200)), vec![i as u8; 500]);
    }
    write_tree(&at("long"), &long);
    let tiny = WriteOptions {
        block_size: 1,
        ..Default::default()
    };
    corfs::pack_dir(&at("long"), &at("fallback.corfs"), tiny).unwrap();
    let (bytes, h, data_start) = layout(&at("fallback.corfs"));
    assert_eq!(
        h.root.offset + h.root.length,
        bytes.len() as u64,
        "at the end"
    );
    assert!(data_start > 64, "a reservation was made");
    assert!(bytes[64..data_start as usize].iter().all(|&b| b == 0));
    assert!(bytes.len() as u64 > PREFIX);
    assert_eq!(
        open_log(&bytes, &long),
        vec![(0, PREFIX), (h.root.offset, h.root.length)]
    );

    // A front root larger than the prefix: the second request is only its tail.
    let mut many = Model::new();
    for i in 0..3000u32 {
        many.insert(format!("d{}/f{i:05}", i % 10), i.to_le_bytes().to_vec());
    }
    let opts = WriteOptions {
        block_size: 1,
        root_reserve: 1 << 20,
        ..Default::default()
    };
    write_opts(&at("bigroot.corfs"), opts, &many);
    let (bytes, h, _) = layout(&at("bigroot.corfs"));
    assert_eq!(h.root.offset, 64);
    let root_end = 64 + h.root.length;
    assert!(root_end > PREFIX, "root of {} bytes", h.root.length);
    assert_eq!(
        open_log(&bytes, &many),
        vec![(0, PREFIX), (PREFIX, root_end - PREFIX)]
    );

    // Smaller than the prefix: one request, root at the front or not, no over-read.
    let small = model();
    write_tree(&at("small"), &small);
    corfs::pack_dir(&at("small"), &at("small.corfs"), WriteOptions::default()).unwrap();
    write_opts(&at("small-end.corfs"), WriteOptions::default(), &small);
    for name in ["small.corfs", "small-end.corfs"] {
        let (bytes, ..) = layout(&at(name));
        assert!((bytes.len() as u64) < PREFIX);
        assert_eq!(open_log(&bytes, &small), vec![(0, PREFIX)], "{name}");
    }

    // A source that returns more than the prefix asked for breaks the contract.
    let (bytes, ..) = layout(&at("packed.corfs"));
    let liar = Src(Arc::new(Mem {
        data: bytes,
        overlong: true,
        ..Default::default()
    }));
    assert_eq!(
        kind_of(Archive::open_remote(liar, RemoteOptions::default())),
        RemoteErrorKind::Other
    );
}

// ---- get_many ----------------------------------------------------------------------

fn open_gap(src: &Src, merge_gap_bytes: u64) -> Archive {
    let opts = RemoteOptions {
        merge_gap_bytes,
        ..RemoteOptions::default()
    };
    Archive::open_remote(header_only(src), opts).unwrap()
}

/// Every file's extent, by path as spelled in the archive.
fn extents_of(path: &std::path::Path) -> BTreeMap<String, corfs::Extent> {
    let local = Archive::open_mapped(path).unwrap();
    let mut out = BTreeMap::new();
    let mut e = local.entries().unwrap();
    while let Some(entry) = e.next().unwrap() {
        if let corfs::Entry::File { path, extent, .. } = entry {
            out.insert(path.to_owned(), extent);
        }
    }
    out
}

/// xorshift: deterministic, so a failure names a reproducible case.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// `get_many` of random selections (duplicates, missing paths, directories, empty and
/// deduplicated files, wrong case where the archive ignores it) equals per-path `get`,
/// for several gap settings, including an error for an invalid path.
fn check_get_many_matches_get(bytes: Vec<u8>, pool: &[String]) {
    let src = Src::new(bytes);
    for gap in [0, 1, 40, 64 << 10, u64::MAX] {
        let a = open_gap(&src, gap);
        let mut rng = Rng(gap ^ 0x5DEE_CE66);
        for round in 0..300 {
            let n = rng.below(12);
            let paths: Vec<&str> = (0..n)
                .map(|_| pool[rng.below(pool.len())].as_str())
                .collect();
            let want: Result<Vec<_>> = paths.iter().map(|p| a.get(p)).collect();
            match (a.get_many(&paths), want) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "gap {gap}, round {round}: {paths:?}"),
                (Err(_), Err(_)) => {}
                (got, want) => panic!("gap {gap}, {paths:?}: {got:?} vs {want:?}"),
            }
        }
    }
}

#[test]
fn get_many_matches_get() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let mut m = model();
    // Copies of other files' contents, near and far, for deduplication.
    for (i, src) in ["a/f01", "c/f03", "f05", "a/b/f02"].iter().enumerate() {
        let d = m[*src].clone();
        m.insert(format!("a/dup{i}"), d.clone());
        m.insert(format!("日本/dup{i}"), d);
    }
    let opts = WriteOptions {
        block_size: 64,
        dedup: corfs::Dedup::Archive,
        ..Default::default()
    };
    write_opts(&path, opts, &m);
    let mut pool: Vec<String> = m.keys().cloned().collect();
    pool.extend(
        [
            "", "a", "a/b", "日本", "missing", "a/f0", "A/F01", "/bad", "a//b",
        ]
        .map(String::from),
    );
    check_get_many_matches_get(std::fs::read(&path).unwrap(), &pool);
}

#[test]
fn get_many_matches_get_case_insensitive() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let mut m = Model::new();
    for (k, (p, d)) in model().into_iter().enumerate() {
        // Mixed-case names (a directory keeps one spelling), so that queries in
        // another case must be folded.
        let p = match p.rsplit_once('/') {
            Some((dir, name)) if k % 2 == 0 => format!("{dir}/{}", name.to_uppercase()),
            None if k % 2 == 0 => p.to_uppercase(),
            _ => p,
        };
        m.insert(p, d);
    }
    let opts = WriteOptions {
        block_size: 64,
        case_insensitive: true,
        dedup: corfs::Dedup::Archive,
        ..Default::default()
    };
    write_opts(&path, opts, &m);
    let mut pool: Vec<String> = Vec::new();
    for p in m.keys() {
        pool.extend([p.clone(), p.to_lowercase(), p.to_uppercase()]);
    }
    pool.extend(["", "A", "a/B", "missing"].map(String::from));
    let bytes = std::fs::read(&path).unwrap();
    let a = open(&Src::new(bytes.clone()));
    // Wrong-case queries really find files, or the comparison would prove little.
    let wrong = m.keys().find(|p| p.contains('F')).unwrap().to_lowercase();
    assert!(a.get_many(&[&wrong]).unwrap()[0].is_some(), "{wrong}");
    check_get_many_matches_get(bytes, &pool);
}

/// A small archive whose data layout is known: `a/0`..`a/9` (100 bytes each) back to
/// back, then `b/big` (1000 bytes), then `c/0`, `c/1` (50 bytes), `d/empty`, and
/// `e/x`, `e/y`, `f/z` with one shared (deduplicated) content.
fn counted_archive(tmp: &tempfile::TempDir) -> (Vec<u8>, BTreeMap<String, corfs::Extent>, Model) {
    let path = tmp.path().join("t.corfs");
    let mut m = Model::new();
    for i in 0..10u8 {
        m.insert(format!("a/{i}"), vec![i; 100]);
    }
    m.insert("b/big".into(), vec![0xB; 1000]);
    m.insert("c/0".into(), vec![0xC0; 50]);
    m.insert("c/1".into(), vec![0xC1; 50]);
    m.insert("d/empty".into(), vec![]);
    for p in ["e/x", "e/y", "f/z"] {
        m.insert(p.into(), b"shared content".to_vec());
    }
    let opts = WriteOptions {
        block_size: 64,
        dedup: corfs::Dedup::Archive,
        ..Default::default()
    };
    write_opts(&path, opts, &m);
    let ext = extents_of(&path);
    // The layout the assertions below rely on.
    assert_eq!(ext["a/9"].offset, ext["a/0"].offset + 900);
    assert_eq!(ext["b/big"].offset, ext["a/9"].offset + 100);
    assert_eq!(ext["c/0"].offset, ext["b/big"].offset + 1000);
    assert_eq!(ext["e/y"], ext["e/x"]);
    assert_eq!(ext["f/z"], ext["e/x"]);
    (std::fs::read(&path).unwrap(), ext, m)
}

/// Looks every path up once, so that the following requests are data only.
fn warm(a: &Archive, src: &Src, m: &Model) {
    for p in m.keys() {
        a.stat(p).unwrap();
    }
    src.take_log();
}

#[test]
fn get_many_request_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let (bytes, ext, m) = counted_archive(&tmp);
    let src = Src::new(bytes);
    let a = open_gap(&src, 1000);
    warm(&a, &src, &m);
    let want = |paths: &[&str]| -> Vec<Option<Cow<'_, [u8]>>> {
        paths
            .iter()
            .map(|p| m.get(*p).map(|d| Cow::Borrowed(d.as_slice())))
            .collect()
    };

    assert!(a.get_many(&[]).unwrap().is_empty());
    assert_eq!(src.take_log(), vec![], "empty input: no request");

    // Ten adjacent files, asked in any order: one request for exactly their union.
    let tens: Vec<String> = (0..10).rev().map(|i| format!("a/{i}")).collect();
    let tens: Vec<&str> = tens.iter().map(String::as_str).collect();
    assert_eq!(a.get_many(&tens).unwrap(), want(&tens));
    assert_eq!(src.take_log(), vec![(ext["a/0"].offset, 1000)]);

    // Gap boundary: `b/big` (1000 bytes) lies between `a/9` and `c/0`.
    let across = ["c/0", "a/9"];
    assert_eq!(a.get_many(&across).unwrap(), want(&across));
    assert_eq!(
        src.take_log(),
        vec![(ext["a/9"].offset, 1150)],
        "gap = max_gap"
    );
    let narrow = open_gap(&src, 999);
    warm(&narrow, &src, &m);
    assert_eq!(narrow.get_many(&across).unwrap(), want(&across));
    assert_eq!(
        src.take_log(),
        vec![(ext["a/9"].offset, 100), (ext["c/0"].offset, 50)],
        "gap = max_gap + 1"
    );
    // Gap 0 still merges directly adjacent files.
    let zero = open_gap(&src, 0);
    warm(&zero, &src, &m);
    let pair = ["c/1", "c/0"];
    assert_eq!(zero.get_many(&pair).unwrap(), want(&pair));
    assert_eq!(src.take_log(), vec![(ext["c/0"].offset, 100)]);

    // Deduplicated files and repeated paths: fetched once, each position its own copy.
    let dups = ["e/x", "f/z", "e/y", "e/x", "missing", "a", "d/empty"];
    assert_eq!(a.get_many(&dups).unwrap(), want(&dups));
    let e = ext["e/x"];
    assert_eq!(src.take_log(), vec![(e.offset, e.length)]);

    // Nothing that needs data: no request at all (the index is warm).
    let none = ["d/empty", "missing", "a", "d/empty"];
    assert_eq!(a.get_many(&none).unwrap(), want(&none));
    assert_eq!(src.take_log(), vec![]);

    // A failed range fails the whole call; a retry succeeds.
    src.0.fail_once.lock().unwrap().insert(ext["a/0"].offset);
    assert_eq!(kind_of(a.get_many(&tens)), INJECTED);
    assert_eq!(src.take_log().len(), 1);
    assert_eq!(a.get_many(&tens).unwrap(), want(&tens));
    assert_eq!(src.take_log().len(), 1);

    // Cold: the index blocks of the paths (the same ones `get` would fetch), then data.
    let cold = open_gap(&src, 1000);
    src.take_log();
    let five = ["a/0", "a/1", "a/2", "a/3", "a/4"];
    assert_eq!(cold.get_many(&five).unwrap(), want(&five));
    let log = src.take_log();
    assert_eq!(log.last(), Some(&(ext["a/0"].offset, 500)));
    let fresh = open_gap(&src, 1000);
    src.take_log();
    for p in five {
        fresh.stat(p).unwrap();
    }
    assert_eq!(
        src.take_log(),
        log[..log.len() - 1],
        "same block fetches as lookups"
    );
}

#[test]
fn get_many_detects_a_corrupt_member() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut bytes, ext, m) = counted_archive(&tmp);
    bytes[(ext["a/5"].offset + 42) as usize] ^= 1;
    let src = Src::new(bytes);
    let a = open_gap(&src, 1000);
    let all: Vec<&str> = m.keys().map(String::as_str).collect();
    match a.get_many(&all) {
        Err(Error::Corrupt { at, .. }) => assert_eq!(at, "a/5"),
        r => panic!("expected a CRC error, got {r:?}"),
    }
    // The same request without the corrupt file is fine.
    let rest: Vec<&str> = all.iter().copied().filter(|p| *p != "a/5").collect();
    let got = a.get_many(&rest).unwrap();
    for (p, g) in rest.iter().zip(got) {
        assert_eq!(g.as_deref(), m.get(*p).map(Vec::as_slice), "{p}");
    }
}

/// Requests (index blocks / data) and bytes of one operation on a fresh or warm archive.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
struct Cost {
    block_reqs: usize,
    data_reqs: usize,
    data_bytes: u64,
}

impl std::fmt::Display for Cost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} block + {} data requests, {} data bytes",
            self.block_reqs, self.data_reqs, self.data_bytes
        )
    }
}

/// Runs `op` and splits what it requested into index-block and data requests.
fn cost(src: &Src, blocks: &HashSet<(u64, u64)>, op: impl FnOnce()) -> Cost {
    src.take_log();
    op();
    let mut c = Cost::default();
    for r in src.take_log() {
        if blocks.contains(&r) {
            c.block_reqs += 1;
        } else {
            c.data_reqs += 1;
            c.data_bytes += r.1;
        }
    }
    c
}

/// `(offset, length)` of every index block.
fn block_set(bytes: &[u8]) -> HashSet<(u64, u64)> {
    let h = Header::parse(bytes).unwrap();
    let r = h.root;
    let root = Table::parse(&bytes[r.offset as usize..(r.offset + r.length) as usize]).unwrap();
    let mut out = HashSet::new();
    let mut c = root.cursor(0).unwrap();
    while let Some((_, e)) = c.next().unwrap() {
        out.insert((e.offset, e.length));
    }
    out
}

/// `get_many(paths)` against one `get` per path, each on a fresh archive (cold index)
/// and again with the index warm. Returns (many cold, gets cold, many warm, gets warm).
fn compare(src: &Src, blocks: &HashSet<(u64, u64)>, gap: u64, paths: &[&str]) -> [Cost; 4] {
    let a = open_gap(src, gap);
    let many_cold = cost(src, blocks, || {
        a.get_many(paths).unwrap();
    });
    let many_warm = cost(src, blocks, || {
        a.get_many(paths).unwrap();
    });
    let b = open_gap(src, gap);
    let gets_cold = cost(src, blocks, || {
        for p in paths {
            b.get(p).unwrap().unwrap();
        }
    });
    let gets_warm = cost(src, blocks, || {
        for p in paths {
            b.get(p).unwrap().unwrap();
        }
    });
    [many_cold, gets_cold, many_warm, gets_warm]
}

fn report(label: &str, c: &[Cost; 4]) {
    eprintln!("{label}");
    eprintln!("  cold  get_many: {}", c[0]);
    eprintln!("  cold  get x{:<4} {}", "", c[1]);
    eprintln!("  warm  get_many: {}", c[2]);
    eprintln!("  warm  get x{:<4} {}", "", c[3]);
}

/// Deterministic incompressible-looking bytes, so that nothing deduplicates.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    (0..len).map(|_| r.below(256) as u8).collect()
}

/// Scenario (a): Shapefile datasets packed with `pack_dir`. Prints the measured counts
/// (`cargo test -p corfs --test remote scenario -- --nocapture`).
#[test]
fn scenario_shapefiles() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = Model::new();
    let mut seed = 1;
    for city in ["kobe", "kyoto", "nara", "osaka"] {
        for (k, name) in ["buildings", "rivers", "roads"].iter().enumerate() {
            // Records drive the sizes as in real Shapefiles: .shx is 100 + 8 bytes per
            // record, .dbf a fixed-width row per record, .shp the geometry.
            let records = 1500 + 700 * k + city.len() * 100;
            let sizes = [
                ("cpg", 5),
                ("dbf", 33 + 32 * 4 + records * 60),
                ("prj", 420),
                ("shp", 100 + records * 120),
                ("shx", 100 + records * 8),
            ];
            for (ext, len) in sizes {
                seed += 1;
                m.insert(format!("map/{city}/{name}.{ext}"), noise(seed, len));
            }
        }
        for (other, len) in [
            ("README.txt", 2_000),
            ("metadata.xml", 9_000),
            ("thumb.png", 40_000),
        ] {
            seed += 1;
            m.insert(format!("map/{city}/{other}"), noise(seed, len));
        }
    }
    write_tree(&tmp.path().join("src"), &m);
    let dst = tmp.path().join("shp.corfs");
    corfs::pack_dir(&tmp.path().join("src"), &dst, WriteOptions::default()).unwrap();
    let bytes = std::fs::read(&dst).unwrap();
    let ext = extents_of(&dst);
    let blocks = block_set(&bytes);
    let src = Src::new(bytes);
    let default_gap = RemoteOptions::default().merge_gap_bytes;

    let set = |exts: &[&str]| -> Vec<String> {
        exts.iter()
            .map(|e| format!("map/osaka/roads.{e}"))
            .collect()
    };
    let total = |paths: &[String]| paths.iter().map(|p| ext[p].length).sum::<u64>();
    eprintln!(
        "scenario (a): {} files, {} index blocks, {} bytes",
        m.len(),
        blocks.len(),
        src.0.data.len()
    );
    for p in set(&["cpg", "dbf", "prj", "shp", "shx"]) {
        eprintln!("  {p}: {} bytes at {}", ext[&p].length, ext[&p].offset);
    }

    let five = set(&["cpg", "dbf", "prj", "shp", "shx"]);
    let five: Vec<&str> = five.iter().map(String::as_str).collect();
    let c = compare(&src, &blocks, default_gap, &five);
    report("(a) one dataset, all five files, default gap", &c);
    let union = total(&set(&["cpg", "dbf", "prj", "shp", "shx"]));
    assert_eq!(
        (c[2].data_reqs, c[2].data_bytes),
        (1, union),
        "adjacent: one request, no waste"
    );
    assert_eq!((c[3].data_reqs, c[3].data_bytes), (5, union));
    assert_eq!(c[0].block_reqs, c[1].block_reqs, "same index fetches");

    let side = set(&["cpg", "prj", "shx"]);
    let side: Vec<&str> = side.iter().map(String::as_str).collect();
    let c = compare(&src, &blocks, default_gap, &side);
    report("(a) sidecars .cpg/.prj/.shx only, default gap", &c);
    // `.dbf` and `.shp` lie between them and are larger than the default gap.
    assert_eq!(c[2].data_reqs, 3);
    assert_eq!(c[2].data_bytes, total(&set(&["cpg", "prj", "shx"])));
    let wide = 1 << 20;
    let c = compare(&src, &blocks, wide, &side);
    report("(a) sidecars .cpg/.prj/.shx only, gap 1 MiB", &c);
    assert_eq!((c[2].data_reqs, c[2].data_bytes), (1, union));
}

/// Scenario (b): an XYZ tile tree and a 4x4 viewport at one zoom. Prints the measured
/// counts (`cargo test -p corfs --test remote scenario -- --nocapture`).
#[test]
fn scenario_tiles() {
    let tmp = tempfile::tempdir().unwrap();
    let mut m = Model::new();
    for z in 8u32..=10 {
        let n = 1u32 << (z - 5);
        for x in 0..n {
            for y in 0..n {
                let seed = u64::from(z << 20 | x << 10 | y);
                let len = 2_000 + (seed.wrapping_mul(2_654_435_761) % 4_000) as usize;
                m.insert(format!("tiles/{z}/{x}/{y}.png"), noise(seed, len));
            }
        }
    }
    write_tree(&tmp.path().join("src"), &m);
    let dst = tmp.path().join("tiles.corfs");
    corfs::pack_dir(&tmp.path().join("src"), &dst, WriteOptions::default()).unwrap();
    let bytes = std::fs::read(&dst).unwrap();
    let ext = extents_of(&dst);
    let blocks = block_set(&bytes);
    let src = Src::new(bytes);

    // Viewport x 10..14, y 20..24 at z 10 (a 32x32 grid). The names sort as strings,
    // and these ranges are consecutive in that order too.
    let view: Vec<String> = (10..14)
        .flat_map(|x| (20..24).map(move |y| format!("tiles/10/{x}/{y}.png")))
        .collect();
    let view: Vec<&str> = view.iter().map(String::as_str).collect();
    let wanted: u64 = view.iter().map(|p| ext[*p].length).sum();
    // The largest gap between the runs of consecutive columns.
    let mut runs: Vec<(u64, u64)> = view
        .iter()
        .map(|p| (ext[*p].offset, ext[*p].end().unwrap()))
        .collect();
    runs.sort();
    let max_gap = runs.windows(2).map(|w| w[1].0 - w[0].1).max().unwrap();
    eprintln!(
        "scenario (b): {} tiles, {} index blocks, {} bytes; viewport 16 tiles, {wanted} bytes; \
         largest gap between columns {max_gap} bytes",
        m.len(),
        blocks.len(),
        src.0.data.len()
    );

    let c = compare(
        &src,
        &blocks,
        RemoteOptions::default().merge_gap_bytes,
        &view,
    );
    report("(b) 4x4 viewport, default gap", &c);
    assert_eq!(
        (c[2].data_reqs, c[2].data_bytes),
        (4, wanted),
        "one request per column"
    );
    assert_eq!((c[3].data_reqs, c[3].data_bytes), (16, wanted));
    let c = compare(&src, &blocks, max_gap, &view);
    report(
        &format!("(b) 4x4 viewport, gap {max_gap} (bridges a column)"),
        &c,
    );
    assert_eq!(c[2].data_reqs, 1);
    let first = runs[0].0;
    assert_eq!(c[2].data_bytes, runs.last().unwrap().1 - first);
}

/// Kind and length, the part of a `Stat` a model of the tree knows.
fn kl(s: Stat) -> (Kind, u64) {
    (s.kind(), s.len())
}
