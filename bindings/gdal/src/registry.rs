//! Process-wide cache of open archives, so that a driver opening a dozen sidecar
//! files (and GDAL `stat`ing many more) maps and parses each archive once.

use corfs::Archive;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// Enough for an application working with a handful of archives at once; each entry
/// is one mapping plus a parsed root, and evicting only costs a re-open.
pub const CAPACITY: usize = 16;

pub struct Registry {
    capacity: usize,
    map: Mutex<Map>,
    /// Successful `Archive::open` calls, so tests can see that the cache is used.
    opens: AtomicUsize,
}

struct Map {
    entries: BTreeMap<PathBuf, Cached>,
    tick: u64,
}

struct Cached {
    archive: Archive,
    stamp: Stamp,
    last_used: u64,
}

/// What identifies "the same file" between uses. An archive must not be modified
/// while open, but one replaced between uses (a new file renamed over the old) has to
/// be picked up; length or mtime differ then.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: Option<SystemTime>,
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

    /// The archive at `path`, from the cache if the file is unchanged.
    pub fn get(&self, path: &Path) -> corfs::Result<Archive> {
        let key = std::fs::canonicalize(path).map_err(|e| at(path, e))?;
        let meta = std::fs::metadata(&key).map_err(|e| at(path, e))?;
        let stamp = Stamp {
            len: meta.len(),
            mtime: meta.modified().ok(),
        };
        let mut m = self.lock();
        m.tick += 1;
        let tick = m.tick;
        if let Some(c) = m.entries.get_mut(&key) {
            if c.stamp == stamp {
                c.last_used = tick;
                return Ok(c.archive.clone());
            }
        }
        // Opened with the lock held, so concurrent first uses of one archive share one
        // mapping. A local open is a mapping, the header and the root's CRC (no reads
        // that grow with the file count), so others wait briefly. Remote archives
        // (stage 2) will need per-entry waiting instead, not a lock held over requests.
        let archive = Archive::open(&key)?;
        self.opens.fetch_add(1, Ordering::Relaxed);
        if !m.entries.contains_key(&key) && m.entries.len() >= self.capacity {
            if let Some(oldest) = m
                .entries
                .iter()
                .min_by_key(|(_, c)| c.last_used)
                .map(|(k, _)| k.clone())
            {
                // Open files keep their own `Archive` clone, so eviction never
                // invalidates a handle; it only drops the cache's reference.
                m.entries.remove(&oldest);
            }
        }
        m.entries.insert(
            key,
            Cached {
                archive: archive.clone(),
                stamp,
                last_used: tick,
            },
        );
        Ok(archive)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Map> {
        // A panic while holding the lock cannot leave the map inconsistent in a way that
        // matters (worst case a stale cache entry), so recover instead of failing forever.
        self.map.lock().unwrap_or_else(|e| e.into_inner())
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
}
