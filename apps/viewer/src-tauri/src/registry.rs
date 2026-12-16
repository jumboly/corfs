//! Open archives by id. Ids are never reused within a process, so a URL or a cursor
//! that outlives its archive can only miss, never reach another archive.

use crate::error::{AppError, AppResult, ErrorKind};
use crate::remote::{Stats, StatsView};
use crate::sorted::SnapshotCache;
use corfs::Archive;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

pub type ArchiveId = u32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveInfo {
    /// The file path, or the URL of a remote archive (fragment dropped); for a
    /// collection, of its manifest.
    pub path: String,
    /// Opened by URL: browsing works, whole-archive scans (verify, extract, search) do not.
    pub remote: bool,
    /// Whether the whole-archive scans are available: a single local archive only (not
    /// remote, not a collection).
    pub scannable: bool,
    /// The manifest's row count for a collection (spec/collection.md); `None` for a
    /// single archive. The header facts below are `None` for a collection: counting
    /// them would open every archive.
    pub collection_rows: Option<usize>,
    pub file_count: Option<u64>,
    pub archive_length: Option<u64>,
    pub block_count: Option<usize>,
    pub case_insensitive: bool,
    /// The root table's extent: where it sits shows whether a remote reader can open
    /// the archive with one request (right after the header) or needs two.
    pub root_offset: Option<u64>,
    pub root_length: Option<u64>,
    /// Root table plus every index block.
    pub index_bytes: Option<u64>,
    /// Identity of what was opened, so the UI can tell at the next launch whether the
    /// same archive is still there: `len:mtime` of a file, `remote:len:root CRC` of a
    /// URL (both known without an extra request).
    pub fingerprint: String,
    /// `/vsicorfs/<archive>` for "copy GDAL path" (`gdal::prefix`; a URL goes through
    /// GDAL's `/vsicurl/`); `None` when no GDAL path can name this archive.
    pub gdal_prefix: Option<String>,
}

pub struct Opened {
    pub archive: corfs::Archive,
    origin: Origin,
    /// Sorted listings of recently shown small directories; dropped with the archive.
    pub snapshots: SnapshotCache,
}

enum Origin {
    File {
        path: PathBuf,
        /// File identity at open time (docs/viewer-plan.md §5): a mapped file that is
        /// modified in place shows changed bytes, and truncation can raise SIGBUS. We
        /// cannot prevent that, but we can notice it and stop reading.
        stamp: Stamp,
    },
    /// Not watched for changes: the library checks the server's ETag and length on
    /// every response instead, and a check would cost a request.
    Url { stats: Arc<Stats> },
    /// A collection. Not watched either: the manifest was read whole at open and is
    /// not read again (spec/collection.md §9), and its archives are immutable by the
    /// same rule and checked against the manifest when first used. `stats` for one
    /// opened by URL.
    Collection { stats: Option<Arc<Stats>> },
}

impl Opened {
    /// Requests and bytes so far; `None` for a local archive or collection.
    pub fn stats(&self) -> Option<StatsView> {
        match &self.origin {
            Origin::File { .. } | Origin::Collection { stats: None } => None,
            Origin::Url { stats } | Origin::Collection { stats: Some(stats) } => Some(stats.view()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: Option<SystemTime>,
}

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    let m = std::fs::metadata(path)?;
    Ok(Stamp {
        len: m.len(),
        mtime: m.modified().ok(),
    })
}

impl Stamp {
    /// `len:mtime` (nanoseconds since the epoch, or `-` when the file system has none).
    fn fingerprint(&self) -> String {
        let t = self
            .mtime
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or_else(|| "-".to_owned(), |d| d.as_nanos().to_string());
        format!("{}:{t}", self.len)
    }
}

fn info(
    archive: &corfs::Archive,
    path: String,
    remote: bool,
    fingerprint: String,
    gdal: Option<String>,
) -> ArchiveInfo {
    let h = archive.header();
    ArchiveInfo {
        path,
        remote,
        scannable: archive.can_scan(),
        collection_rows: archive.collection_rows(),
        file_count: archive.file_count(),
        archive_length: h.map(|h| h.archive_length),
        block_count: archive.block_count(),
        case_insensitive: archive.is_case_insensitive(),
        root_offset: h.map(|h| h.root.offset),
        root_length: h.map(|h| h.root.length),
        index_bytes: archive.index_bytes(),
        fingerprint,
        gdal_prefix: gdal,
    }
}

#[derive(Default)]
pub struct Registry {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: ArchiveId,
    open: HashMap<ArchiveId, Arc<Opened>>,
}

impl Registry {
    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock (caught by `guard`) leaves the map itself
        // consistent: every mutation is a single insert/remove.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Opens `path`. With `expect` (a fingerprint from an earlier run), a file that is
    /// no longer the same is refused with `Changed` before it is mapped.
    pub fn open(&self, path: &Path, expect: Option<&str>) -> AppResult<(ArchiveId, ArchiveInfo)> {
        // Stamp before mapping: a change in between is then seen by the next check.
        let stamp = stamp(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                AppError::new(ErrorKind::NotFound, format!("{}: {e}", path.display()))
            }
            _ => AppError::new(ErrorKind::Io, format!("{}: {e}", path.display())),
        })?;
        if !std::fs::metadata(path)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err(AppError::new(
                ErrorKind::NotAFile,
                path.display().to_string(),
            ));
        }
        if expect.is_some_and(|e| e != stamp.fingerprint()) {
            return Err(AppError::new(
                ErrorKind::Changed,
                path.display().to_string(),
            ));
        }
        let shown = path.display().to_string();
        // A manifest opens as a collection, its archives mapped as a single archive is
        // (docs/viewer-plan.md: collections). No GDAL path names a collection.
        if crate::remote::is_manifest(&shown) {
            let archive = Archive::open_collection_mapped(path)?;
            let info = info(&archive, shown, false, stamp.fingerprint(), None);
            let id = self.insert(Opened {
                archive,
                origin: Origin::Collection { stats: None },
                snapshots: SnapshotCache::default(),
            })?;
            return Ok((id, info));
        }
        let archive = Archive::open_mapped(path)?;
        let info = info(
            &archive,
            shown.clone(),
            false,
            stamp.fingerprint(),
            crate::gdal::prefix(&shown),
        );
        let id = self.insert(Opened {
            archive,
            origin: Origin::File {
                path: path.to_path_buf(),
                stamp,
            },
            snapshots: SnapshotCache::default(),
        })?;
        Ok((id, info))
    }

    /// Opens the archive at `url` (any accepted spelling; see `remote::normalize`). With
    /// `expect`, an archive that no longer has that fingerprint is refused with `Changed`.
    /// Blocks for the first request (or two).
    pub fn open_url(&self, url: &str, expect: Option<&str>) -> AppResult<(ArchiveId, ArchiveInfo)> {
        let url = crate::remote::normalize(url)?;
        if crate::remote::is_manifest(&url) {
            let (archive, stats, fingerprint) = crate::remote::open_collection(&url)?;
            if expect.is_some_and(|e| e != fingerprint) {
                return Err(AppError::new(
                    ErrorKind::Changed,
                    "the collection manifest at the URL is not the same",
                ));
            }
            let info = info(&archive, url, true, fingerprint, None);
            let id = self.insert(Opened {
                archive,
                origin: Origin::Collection { stats: Some(stats) },
                snapshots: SnapshotCache::default(),
            })?;
            return Ok((id, info));
        }
        let (remote, stats) = crate::remote::open(&url)?;
        let fingerprint = match remote.header() {
            Some(h) => format!("remote:{}:{:08x}", h.archive_length, h.root.crc32c),
            None => String::new(),
        };
        if expect.is_some_and(|e| e != fingerprint) {
            return Err(AppError::new(
                ErrorKind::Changed,
                "the archive at the URL is not the same",
            ));
        }
        let archive = remote;
        let gdal = crate::gdal::prefix(&format!("/vsicurl/{url}"));
        let info = info(&archive, url, true, fingerprint, gdal);
        let id = self.insert(Opened {
            archive,
            origin: Origin::Url { stats },
            snapshots: SnapshotCache::default(),
        })?;
        Ok((id, info))
    }

    fn insert(&self, opened: Opened) -> AppResult<ArchiveId> {
        let mut s = self.state();
        s.next = s
            .next
            .checked_add(1)
            .ok_or_else(|| AppError::new(ErrorKind::Internal, "archive ids exhausted"))?;
        let id = s.next;
        s.open.insert(id, Arc::new(opened));
        Ok(id)
    }

    pub fn close(&self, id: ArchiveId) -> bool {
        self.state().open.remove(&id).is_some()
    }

    /// The archive `id`, after checking that its file still looks as it did when it
    /// was opened (local archives only). A changed archive is closed and reported as
    /// `Changed`.
    pub fn get(&self, id: ArchiveId) -> AppResult<Arc<Opened>> {
        let opened = self.state().open.get(&id).cloned().ok_or_else(|| {
            AppError::new(
                ErrorKind::UnknownArchive,
                format!("archive {id} is not open"),
            )
        })?;
        if let Origin::File {
            path,
            stamp: at_open,
        } = &opened.origin
            && stamp(path).ok() != Some(*at_open)
        {
            self.close(id);
            return Err(AppError::new(
                ErrorKind::Changed,
                path.display().to_string(),
            ));
        }
        Ok(opened)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::pack;

    #[test]
    fn open_get_close() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("x/a.txt", b"hello")], false);
        let r = Registry::default();
        let (id, info) = r.open(&p, None).unwrap();
        assert_eq!(info.file_count, Some(1));
        assert!(!info.case_insensitive && info.scannable && info.collection_rows.is_none());
        assert_eq!(
            info.archive_length,
            Some(std::fs::metadata(&p).unwrap().len())
        );
        assert_eq!(
            r.get(id)
                .unwrap()
                .archive
                .get("x/a.txt")
                .unwrap()
                .as_deref(),
            Some(&b"hello"[..])
        );
        let (id2, _) = r.open(&p, None).unwrap();
        assert_ne!(id, id2, "ids are not reused");
        assert!(r.close(id));
        assert!(!r.close(id));
        assert_eq!(r.get(id).err().unwrap().kind, ErrorKind::UnknownArchive);
        assert!(r.get(id2).is_ok());
    }

    #[test]
    fn missing_and_corrupt_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let r = Registry::default();
        assert_eq!(
            r.open(&dir.path().join("nope.corfs"), None)
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            r.open(dir.path(), None).unwrap_err().kind,
            ErrorKind::NotAFile
        );
        let junk = dir.path().join("junk.corfs");
        std::fs::write(&junk, vec![7u8; 4096]).unwrap();
        assert_eq!(r.open(&junk, None).unwrap_err().kind, ErrorKind::Corrupt);
        let short = dir.path().join("short.corfs");
        std::fs::write(&short, b"tiny").unwrap();
        assert_eq!(r.open(&short, None).unwrap_err().kind, ErrorKind::Corrupt);
        // A valid archive with one flipped byte in its root table.
        let p = pack(dir.path(), "ok.corfs", &[("a", b"1")], false);
        let mut bytes = std::fs::read(&p).unwrap();
        let (id, info) = r.open(&p, None).unwrap();
        r.close(id);
        bytes[info.root_offset.unwrap() as usize] ^= 0xFF;
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(r.open(&p, None).unwrap_err().kind, ErrorKind::Corrupt);
    }

    #[test]
    fn info_and_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("x/a.txt", b"hello")], false);
        let r = Registry::default();
        let (id, info) = r.open(&p, None).unwrap();
        let a = &r.get(id).unwrap().archive;
        assert_eq!(info.index_bytes, a.index_bytes());
        assert!(info.index_bytes >= info.root_length);
        assert!(info.index_bytes.is_some());
        assert_eq!(
            info.gdal_prefix.as_deref(),
            Some(format!("/vsicorfs/{}", p.display()).as_str())
        );
        // The same file opens with its fingerprint; a rewritten one does not.
        let (_, again) = r.open(&p, Some(&info.fingerprint)).unwrap();
        assert_eq!(again.fingerprint, info.fingerprint);
        assert_eq!(
            r.open(&p, Some("1:2")).unwrap_err().kind,
            ErrorKind::Changed
        );
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut f, b"x").unwrap();
        drop(f);
        assert_eq!(
            r.open(&p, Some(&info.fingerprint)).unwrap_err().kind,
            ErrorKind::Changed
        );
        std::fs::remove_file(&p).unwrap();
        assert_eq!(
            r.open(&p, Some(&info.fingerprint)).unwrap_err().kind,
            ErrorKind::NotFound
        );
    }

    /// A `.json` file opens as a collection: browsing works, scans are refused as for a
    /// remote archive, header facts are absent, and the manifest is its identity.
    #[test]
    fn a_manifest_opens_as_a_collection() {
        let dir = tempfile::tempdir().unwrap();
        // Rows do not overlap (spec/collection.md): each archive owns one subtree.
        let x = pack(dir.path(), "x.corfs", &[("x/a.txt", b"xa")], false);
        let y = pack(
            dir.path(),
            "y.corfs",
            &[("y/b.txt", b"yb"), ("y/sub/c.txt", b"yc")],
            false,
        );
        let m =
            crate::testutil::manifest(dir.path(), "m.corfs.json", &[("x", &x), ("y", &y)], false);
        let r = Registry::default();
        let (id, info) = r.open(&m, None).unwrap();
        assert_eq!(info.collection_rows, Some(2));
        assert!(!info.remote && !info.scannable);
        assert_eq!(
            (
                info.file_count,
                info.archive_length,
                info.block_count,
                info.index_bytes
            ),
            (None, None, None, None)
        );
        assert_eq!(info.gdal_prefix, None);
        let o = r.get(id).unwrap();
        assert_eq!(
            o.archive.get("x/a.txt").unwrap().as_deref(),
            Some(&b"xa"[..])
        );
        assert_eq!(
            o.archive.get("y/sub/c.txt").unwrap().as_deref(),
            Some(&b"yc"[..])
        );
        assert!(o.archive.is_mapped());
        assert!(o.stats().is_none());
        assert_eq!(
            crate::source::local(&o.archive).err().unwrap().kind,
            ErrorKind::NotForRemote
        );
        // Above the rows the listing is the rows' names; below, the owner's listing.
        let names = |d: &str| -> Vec<String> {
            crate::listing::list_dir(&o.archive, d, None, 100, false)
                .unwrap()
                .entries
                .into_iter()
                .map(|e| e.name)
                .collect()
        };
        assert_eq!(names(""), ["x", "y"]);
        assert_eq!(names("y"), ["sub", "b.txt"]);
        assert_eq!(names("y/sub"), ["c.txt"]);
        // Reopening checks the manifest's fingerprint.
        r.open(&m, Some(&info.fingerprint)).unwrap();
        assert_eq!(
            r.open(&m, Some("1:2")).unwrap_err().kind,
            ErrorKind::Changed
        );
        // A broken collection opens (only the manifest is read) and fails where it is
        // used, as damaged data.
        std::fs::remove_file(&x).unwrap();
        let (id, _) = r.open(&m, None).unwrap();
        let e: AppError = r
            .get(id)
            .unwrap()
            .archive
            .stat("x/a.txt")
            .unwrap_err()
            .into();
        assert_eq!(e.kind, ErrorKind::Corrupt);
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{}").unwrap();
        assert_eq!(r.open(&bad, None).unwrap_err().kind, ErrorKind::Corrupt);
        // A row covering another row's path is refused when the manifest is read.
        let overlap = crate::testutil::manifest(
            dir.path(),
            "overlap.corfs.json",
            &[("", &y), ("y", &y)],
            false,
        );
        assert_eq!(r.open(&overlap, None).unwrap_err().kind, ErrorKind::Corrupt);
    }

    #[test]
    fn a_changed_file_closes_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("a", b"1")], false);
        let r = Registry::default();
        let (id, _) = r.open(&p, None).unwrap();
        // Appending changes the length (mtime granularity alone could miss a fast write).
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut f, b"x").unwrap();
        drop(f);
        assert_eq!(r.get(id).err().unwrap().kind, ErrorKind::Changed);
        assert_eq!(r.get(id).err().unwrap().kind, ErrorKind::UnknownArchive);
    }
}
