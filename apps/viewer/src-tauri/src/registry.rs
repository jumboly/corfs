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
    /// The file path, or the URL of a remote archive (fragment dropped).
    pub path: String,
    /// Opened by URL: browsing works, whole-archive scans (verify, extract, search) do not.
    pub remote: bool,
    pub file_count: u64,
    pub archive_length: u64,
    pub block_count: usize,
    pub case_insensitive: bool,
    /// The root table's extent: where it sits shows whether a remote reader can open
    /// the archive with one request (right after the header) or needs two.
    pub root_offset: u64,
    pub root_length: u64,
    /// Root table plus every index block.
    pub index_bytes: u64,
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
}

impl Opened {
    /// Requests and bytes so far; `None` for a local archive.
    pub fn stats(&self) -> Option<StatsView> {
        match &self.origin {
            Origin::File { .. } => None,
            Origin::Url { stats } => Some(stats.view()),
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
    fingerprint: String,
    gdal: Option<String>,
) -> ArchiveInfo {
    let h = archive.header();
    ArchiveInfo {
        path,
        remote: !archive.is_mapped(),
        file_count: archive.file_count(),
        archive_length: h.archive_length,
        block_count: archive.block_count(),
        case_insensitive: h.case_insensitive,
        root_offset: h.root.offset,
        root_length: h.root.length,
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
        let archive = Archive::open_mapped(path)?;
        let shown = path.display().to_string();
        let info = info(
            &archive,
            shown.clone(),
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
        let (remote, stats) = crate::remote::open(&url)?;
        let h = remote.header();
        let fingerprint = format!("remote:{}:{:08x}", h.archive_length, h.root.crc32c);
        if expect.is_some_and(|e| e != fingerprint) {
            return Err(AppError::new(
                ErrorKind::Changed,
                "the archive at the URL is not the same",
            ));
        }
        let archive = remote;
        let gdal = crate::gdal::prefix(&format!("/vsicurl/{url}"));
        let info = info(&archive, url, fingerprint, gdal);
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
        assert_eq!(info.file_count, 1);
        assert!(!info.case_insensitive && !info.remote);
        assert_eq!(info.archive_length, std::fs::metadata(&p).unwrap().len());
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
        bytes[info.root_offset as usize] ^= 0xFF;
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
        // GDAL wants `/`, also on Windows.
        let slashes = p.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
        assert_eq!(
            info.gdal_prefix.as_deref(),
            Some(format!("/vsicorfs/{slashes}").as_str())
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
