//! Process-wide cache of open archives, so that a driver opening a dozen sidecar
//! files (and GDAL `stat`ing many more) maps and parses each archive once, and a
//! remote archive's header, root and index blocks are fetched once.

use corfs::Archive;
use corfs::remote::RemoteArchive;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// Enough for an application working with a handful of archives at once; each entry
/// is one mapping (or a remote root and its block cache), and evicting only costs a
/// re-open.
pub const CAPACITY: usize = 16;

pub struct Registry {
    capacity: usize,
    map: Mutex<Map>,
    /// Successful archive opens, so tests can see that the cache is used.
    opens: AtomicUsize,
}

#[derive(Clone)]
enum Opened {
    Local(Archive),
    Remote(RemoteArchive),
}

/// A local archive by its canonical path; one behind another GDAL file system by its
/// VSI path as written (GDAL has no canonical form for those).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Local(PathBuf),
    Vsi(String),
}

struct Map {
    entries: BTreeMap<Key, Entry>,
    tick: u64,
}

struct Entry {
    /// Locked while this archive is being opened, which the map lock never is: a
    /// remote open is network round trips, and users of other archives must not wait
    /// for it. Concurrent first uses of the same archive wait here and share the result.
    slot: Arc<Mutex<Option<(Opened, Stamp)>>>,
    last_used: u64,
}

/// What identifies "the same object" between uses. An archive must not be modified
/// while open, but one replaced between uses (a new file renamed over the old) has to
/// be picked up; length or mtime differ then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub len: u64,
    pub mtime: Option<SystemTime>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding a lock cannot leave the data inconsistent in a way that
    // matters (worst case a stale or empty entry), so recover instead of failing forever.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Registry {
    pub const fn new(capacity: usize) -> Registry {
        Registry {
            capacity,
            map: Mutex::new(Map {
                entries: BTreeMap::new(),
                tick: 0,
            }),
            opens: AtomicUsize::new(0),
        }
    }

    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::Relaxed)
    }

    /// The local archive at `path` (mmap), from the cache if the file is unchanged.
    pub fn get(&self, path: &Path) -> corfs::Result<Archive> {
        let key = std::fs::canonicalize(path).map_err(|e| at(path, e))?;
        let meta = std::fs::metadata(&key).map_err(|e| at(path, e))?;
        let stamp = Stamp {
            len: meta.len(),
            mtime: meta.modified().ok(),
        };
        let open = || Archive::open(&key).map(Opened::Local);
        match self.get_or_open(Key::Local(key.clone()), stamp, open)? {
            Opened::Local(a) => Ok(a),
            Opened::Remote(_) => unreachable!("local keys only hold local archives"),
        }
    }

    /// The archive at VSI path `key`, from the cache if its `stamp` (from GDAL's stat,
    /// taken by the caller) is unchanged; otherwise `open` is called, once even when
    /// several threads ask at the same time.
    pub fn get_remote(
        &self,
        key: &str,
        stamp: Stamp,
        open: impl FnOnce() -> corfs::Result<RemoteArchive>,
    ) -> corfs::Result<RemoteArchive> {
        let open = || open().map(Opened::Remote);
        match self.get_or_open(Key::Vsi(key.to_owned()), stamp, open)? {
            Opened::Remote(a) => Ok(a),
            Opened::Local(_) => unreachable!("VSI keys only hold remote archives"),
        }
    }

    fn get_or_open(
        &self,
        key: Key,
        stamp: Stamp,
        open: impl FnOnce() -> corfs::Result<Opened>,
    ) -> corfs::Result<Opened> {
        let slot = {
            let mut m = self.lock();
            m.tick += 1;
            let tick = m.tick;
            if !m.entries.contains_key(&key) && m.entries.len() >= self.capacity {
                if let Some(oldest) = m
                    .entries
                    .iter()
                    .min_by_key(|(_, c)| c.last_used)
                    .map(|(k, _)| k.clone())
                {
                    // Open files keep their own archive clone, so eviction never
                    // invalidates a handle; it only drops the cache's reference.
                    m.entries.remove(&oldest);
                }
            }
            let e = m.entries.entry(key).or_insert_with(|| Entry {
                slot: Arc::default(),
                last_used: tick,
            });
            e.last_used = tick;
            Arc::clone(&e.slot)
        };
        let mut s = lock(&slot);
        if let Some((a, st)) = &*s {
            if *st == stamp {
                return Ok(a.clone());
            }
        }
        // A failed open leaves the slot as it was (errors are not cached): the next
        // user, or a thread waiting on this slot, tries again.
        let a = open()?;
        self.opens.fetch_add(1, Ordering::Relaxed);
        *s = Some((a.clone(), stamp));
        Ok(a)
    }

    fn lock(&self) -> MutexGuard<'_, Map> {
        lock(&self.map)
    }
}

fn at(path: &Path, e: std::io::Error) -> corfs::Error {
    corfs::Error::Io(std::io::Error::new(
        e.kind(),
        format!("{}: {e}", path.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pack(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        let src = dir.join(format!("{name}.src"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f.txt"), content).unwrap();
        let dst = dir.join(name);
        let _ = fs::remove_file(&dst);
        corfs::pack_dir(&src, &dst, corfs::WriteOptions::default()).unwrap();
        fs::remove_dir_all(&src).unwrap();
        dst
    }

    #[test]
    fn reuses_an_unchanged_archive() {
        let t = tempfile::tempdir().unwrap();
        let a = pack(t.path(), "a.corfs", b"one");
        let r = Registry::new(4);
        let x = r.get(&a).unwrap();
        // A different spelling of the same file hits the same entry.
        let y = r.get(&t.path().join(".").join("a.corfs")).unwrap();
        assert_eq!(r.opens(), 1);
        assert_eq!(x.get("f.txt").unwrap(), Some(&b"one"[..]));
        assert_eq!(y.get("f.txt").unwrap(), Some(&b"one"[..]));
    }

    #[test]
    fn picks_up_a_replaced_archive() {
        let t = tempfile::tempdir().unwrap();
        let a = pack(t.path(), "a.corfs", b"one");
        let r = Registry::new(4);
        let old = r.get(&a).unwrap();
        // Replace by rename, the supported way: the old mapping stays valid.
        let b = pack(t.path(), "b.corfs", b"second version");
        fs::rename(&b, &a).unwrap();
        let new = r.get(&a).unwrap();
        assert_eq!(r.opens(), 2);
        assert_eq!(new.get("f.txt").unwrap(), Some(&b"second version"[..]));
        assert_eq!(old.get("f.txt").unwrap(), Some(&b"one"[..]));
    }

    #[test]
    fn evicts_the_least_recently_used() {
        let t = tempfile::tempdir().unwrap();
        let p: Vec<_> = (0..3)
            .map(|i| pack(t.path(), &format!("{i}.corfs"), b"x"))
            .collect();
        let r = Registry::new(2);
        r.get(&p[0]).unwrap();
        r.get(&p[1]).unwrap();
        r.get(&p[0]).unwrap(); // 1 is now the oldest
        r.get(&p[2]).unwrap(); // evicts 1
        assert_eq!(r.opens(), 3);
        r.get(&p[0]).unwrap();
        r.get(&p[2]).unwrap();
        assert_eq!(r.opens(), 3);
        r.get(&p[1]).unwrap();
        assert_eq!(r.opens(), 4);
        assert!(r.lock().entries.len() <= 2);
    }

    #[test]
    fn errors_are_not_cached() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a.corfs");
        let r = Registry::new(2);
        assert!(r.get(&a).is_err());
        fs::write(
            &a,
            b"not an archive, but long enough to hold a header ......",
        )
        .unwrap();
        assert!(r.get(&a).is_err());
        let b = pack(t.path(), "b.corfs", b"ok");
        fs::rename(&b, &a).unwrap();
        assert!(r.get(&a).is_ok());
        assert_eq!(r.opens(), 1);
    }

    // ---- Remote entries (the open function is supplied, so no GDAL is needed) ----

    /// An in-memory object as a range source.
    struct Mem(Vec<u8>);

    impl corfs::remote::RangeSource for Mem {
        fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
            let r = usize::try_from(offset).unwrap()..usize::try_from(offset + len).unwrap();
            self.0
                .get(r)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| corfs::Error::Remote("out of range".into()))
        }
        fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
            Ok(self.0[..self.0.len().min(max_len as usize)].to_vec())
        }
    }

    fn archive_bytes(content: &[u8]) -> Vec<u8> {
        let t = tempfile::tempdir().unwrap();
        fs::read(pack(t.path(), "m.corfs", content)).unwrap()
    }

    fn stamp(len: u64) -> Stamp {
        Stamp { len, mtime: None }
    }

    #[test]
    fn concurrent_remote_opens_happen_once() {
        let bytes = archive_bytes(b"remote");
        let r = Registry::new(4);
        let calls = AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = Mutex::new(rx);
        std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        r.get_remote("/vsimem/m.corfs", stamp(bytes.len() as u64), || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            // Block the open until the main thread lets it finish, so the
                            // other threads arrive while it is in progress.
                            lock(&rx).recv().unwrap();
                            RemoteArchive::open(Mem(bytes.clone()), Default::default())
                        })
                        .unwrap()
                    })
                })
                .collect();
            // Wait until one thread is inside the open and the others had time to queue.
            while calls.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            tx.send(()).unwrap();
            for h in hs {
                assert_eq!(h.join().unwrap().get("f.txt").unwrap().unwrap(), b"remote");
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(r.opens(), 1);
    }

    #[test]
    fn a_slow_remote_open_does_not_block_other_archives() {
        let bytes = archive_bytes(b"x");
        let t = tempfile::tempdir().unwrap();
        let local = pack(t.path(), "l.corfs", b"local");
        let r = Registry::new(4);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        std::thread::scope(|s| {
            let slow = s.spawn(|| {
                r.get_remote("/vsicurl/http://h/slow.corfs", stamp(1), || {
                    entered_tx.send(()).unwrap();
                    lock(&go_rx).recv().unwrap();
                    RemoteArchive::open(Mem(bytes.clone()), Default::default())
                })
            });
            entered_rx.recv().unwrap();
            // While that open is in progress, other archives (local and remote) open.
            assert!(r.get(&local).is_ok());
            let other = r.get_remote("/vsimem/other.corfs", stamp(2), || {
                RemoteArchive::open(Mem(bytes.clone()), Default::default())
            });
            assert!(other.is_ok());
            go_tx.send(()).unwrap();
            // The stamp does not match the object here; only the registry is under test.
            let _ = slow.join().unwrap();
        });
        assert_eq!(r.opens(), 3);
    }

    #[test]
    fn remote_entries_revalidate_by_stamp_and_do_not_cache_errors() {
        let one = archive_bytes(b"one");
        let two = archive_bytes(b"second version");
        let r = Registry::new(4);
        let key = "/vsicurl/http://h/a.corfs";
        let open = |b: &Vec<u8>| RemoteArchive::open(Mem(b.clone()), Default::default());
        let err = r.get_remote(key, stamp(1), || Err(corfs::Error::Remote("404".into())));
        assert!(err.is_err());
        let a = r.get_remote(key, stamp(1), || open(&one)).unwrap();
        // Same stamp: cached, the closure is not called.
        let b = r
            .get_remote(key, stamp(1), || panic!("must be cached"))
            .unwrap();
        assert_eq!(b.get("f.txt").unwrap().unwrap(), b"one");
        // A different stamp (GDAL's stat saw another size or mtime): opened again.
        let c = r.get_remote(key, stamp(2), || open(&two)).unwrap();
        assert_eq!(c.get("f.txt").unwrap().unwrap(), b"second version");
        assert_eq!(a.get("f.txt").unwrap().unwrap(), b"one");
        assert_eq!(r.opens(), 2);
        // Local and VSI keys never collide, even with the same spelling.
        assert!(r.get(Path::new(key)).is_err());
    }
}
