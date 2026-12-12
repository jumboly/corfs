//! `RemoteArchive` against an in-memory `RangeSource` with a request log and fault hooks.

use corfs::remote::{RangeSource, RemoteArchive, RemoteOptions};
use corfs::{Archive, ArchiveWriter, Error, Metadata, Result, WriteOptions};
use corfs_core::{Header, Kind, Table, decode_key, entry_key};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

/// What `RemoteArchive::open` asks for first.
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
    /// When set, about one request in four fails (pseudo-randomly) and requests
    /// yield the CPU first, so that loads and evictions interleave.
    flaky: AtomicBool,
    requests: AtomicU64,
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
        self.serve(0, max_len.min(self.0.data.len() as u64), max_len)
    }

    fn total_len(&self) -> Option<u64> {
        self.0.total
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
                return Err(Error::Remote("injected random failure".into()));
            }
        }
        if self.0.fail_once.lock().unwrap().remove(&offset) {
            return Err(Error::Remote("injected failure".into()));
        }
        let end = offset.checked_add(len).unwrap() + u64::from(self.0.overlong);
        let r = usize::try_from(offset).unwrap()..usize::try_from(end).unwrap();
        self.0
            .data
            .get(r)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::Remote("out of range".into()))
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
    files.sort_by_key(|(p, _)| entry_key(Kind::File, p.as_bytes(), false));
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
        local: Archive::open(&path).unwrap(),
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
        let key = entry_key(Kind::File, path.as_bytes(), false);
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

fn open(src: &Src) -> RemoteArchive {
    RemoteArchive::open(src.clone(), RemoteOptions::default()).unwrap()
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
        assert_eq!(a.metadata(p).unwrap(), f.local.metadata(p).unwrap(), "{p}");
        let mut file = a.open_file(p).unwrap().unwrap();
        assert_eq!(file.len(), d.len() as u64);
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(&got, d, "{p}");
    }
    for d in f.dirs() {
        assert_eq!(a.metadata(&d).unwrap(), Some(Metadata::Dir), "{d}");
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
        assert_eq!(a.metadata(p).unwrap(), f.local.metadata(p).unwrap(), "{p}");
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

#[test]
fn request_counts() {
    let f = fixture();
    let src = Src::new(f.bytes.clone());
    let a = open(&src);
    // The fixture is smaller than the first request, so the root is in it wherever it is.
    assert!(f.bytes.len() < PREFIX as usize);
    assert_eq!(src.take_log(), vec![(0, PREFIX)]);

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

    assert_eq!(a.get(empty).unwrap(), Some(vec![]));
    assert_eq!(src.take_log().len(), 1, "cold empty file: block only");
    assert_eq!(a.get(empty).unwrap(), Some(vec![]));
    assert_eq!(src.take_log().len(), 0, "warm empty file: nothing");

    // Missing path: one block at most.
    assert!(a.get("a/b/zzz").unwrap().is_none());
    assert!(src.take_log().len() <= 1);

    let fresh = open(&src);
    src.take_log();
    for d in ["a", "a/b", "c", "日本"] {
        assert_eq!(fresh.metadata(d).unwrap(), Some(Metadata::Dir));
        assert!(
            src.take_log().len() <= 2,
            "metadata of a directory: at most two blocks"
        );
    }

    // stat-then-open of a cold file: the stat's block fetch is the one the read needs.
    let fresh = open(&src);
    src.take_log();
    assert!(matches!(
        fresh.metadata(file).unwrap(),
        Some(Metadata::File { .. })
    ));
    assert_eq!(
        src.take_log().len(),
        1,
        "metadata of a cold file: one block"
    );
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
/// `metadata` for a directory entry, `open_file` for a file. Returns its fetch count.
fn touch_with(a: &RemoteArchive, src: &Src, f: &Fixture, b: usize) -> usize {
    src.take_log();
    let d = decode_key(&f.blocks[b].0, false, b"").unwrap();
    let kind = d.kind;
    let path = String::from_utf8([d.parent, d.name.as_bytes()].concat()).unwrap();
    match kind {
        Kind::Dir => assert_eq!(a.metadata(&path).unwrap(), Some(Metadata::Dir)),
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
    let a = RemoteArchive::open(
        src.clone(),
        RemoteOptions {
            block_cache_bytes: cap,
            ..Default::default()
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
    let a = RemoteArchive::open(
        src.clone(),
        RemoteOptions {
            block_cache_bytes: 0,
            ..Default::default()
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
                a.get(&p).unwrap().unwrap()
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
    assert!(matches!(a.get(p), Err(Error::Remote(_))));
    assert_eq!(f.block_requests(&src.take_log(), b), 1);
    assert_eq!(a.get(p).unwrap().as_ref(), Some(d));
    assert_eq!(f.block_requests(&src.take_log(), b), 1, "fetched again");
    assert_eq!(a.get(p).unwrap().as_ref(), Some(d));
    assert_eq!(f.block_requests(&src.take_log(), b), 0, "now cached");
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
                a.get(&p)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    // Exactly one load failed; the waiters retried it themselves.
    assert_eq!(results.iter().filter(|r| r.is_err()).count(), 1);
    for r in results.into_iter().flatten() {
        assert_eq!(r.as_ref(), Some(d));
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
    assert!(matches!(
        RemoteArchive::open(src.clone(), opts),
        Err(Error::Remote(_))
    ));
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
    assert!(matches!(
        RemoteArchive::open(liar, RemoteOptions::default()),
        Err(Error::Remote(_))
    ));

    // Truncated object: the header promises more than exists.
    let short = Src::new(f.bytes[..f.bytes.len() - 1].to_vec());
    assert!(RemoteArchive::open(short, RemoteOptions::default()).is_err());
    assert!(RemoteArchive::open(Src::new(vec![0; 10]), RemoteOptions::default()).is_err());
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
        for i in 0..f.bytes.len() {
            let mut bytes = f.bytes.clone();
            bytes[i] ^= 0xA5;
            let mut seen = false;
            match RemoteArchive::open(Src::new(bytes), RemoteOptions::default()) {
                Err(_) => seen = true,
                Ok(a) => {
                    for (p, d) in &f.model {
                        match a.get(p) {
                            Ok(got) => assert_eq!(got.as_ref(), Some(d), "byte {i}, {p}"),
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
    let a = RemoteArchive::open(
        src.clone(),
        RemoteOptions {
            block_cache_bytes: 2 * biggest,
            ..Default::default()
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
                                assert_eq!(got.as_ref(), Some(want), "{p}");
                                tally(true);
                            }
                            Err(_) => tally(false),
                        },
                        1 => match a.metadata(p) {
                            Ok(m) => {
                                assert_eq!(m, f.local.metadata(p).unwrap(), "{p}");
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
    let flow = a.for_each_dir_entry("p", Some(("s149", Metadata::Dir)), |n, _| {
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
    let flow = a.for_each_dir_entry("p", Some(("top", Metadata::File { len: 0 })), |_, m| {
        assert_eq!(m, Metadata::Dir);
        n += 1;
        std::ops::ControlFlow::<()>::Continue(())
    });
    assert!(flow.unwrap().is_continue());
    assert_eq!(n, subdirs);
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
        let r = RemoteArchive::open(src, RemoteOptions::default());
        assert_eq!(r.is_ok(), ok, "{total:?}");
    }
}

/// The archive at `path`, its header, and where its first file's data starts.
fn layout(path: &std::path::Path) -> (Vec<u8>, Header, u64) {
    let bytes = std::fs::read(path).unwrap();
    let header = Header::parse(&bytes).unwrap();
    let local = Archive::open(path).unwrap();
    local.verify().unwrap();
    let mut e = local.entries();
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
    let a = open(&src);
    let log = src.take_log();
    for (p, d) in model {
        assert_eq!(a.get(p).unwrap().as_ref(), Some(d), "{p}");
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
    assert!(matches!(
        RemoteArchive::open(liar, RemoteOptions::default()),
        Err(Error::Remote(_))
    ));
}
