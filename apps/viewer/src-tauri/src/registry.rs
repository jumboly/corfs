//! Open archives by id. Ids are never reused within a process, so a URL or a cursor
//! that outlives its archive can only miss, never reach another archive.

use crate::error::{AppError, AppResult, ErrorKind};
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
    pub path: String,
    pub file_count: u64,
    pub archive_length: u64,
    pub block_count: usize,
    pub case_insensitive: bool,
    /// The root table's extent: where it sits shows whether a remote reader can open
    /// the archive with one request (right after the header) or needs two.
    pub root_offset: u64,
    pub root_length: u64,
}

pub struct Opened {
    pub archive: Archive,
    path: PathBuf,
    /// File identity at open time (docs/viewer-plan.md §5): a mapped file that is
    /// modified in place shows changed bytes, and truncation can raise SIGBUS. We
    /// cannot prevent that, but we can notice it and stop reading.
    stamp: Stamp,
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

    pub fn open(&self, path: &Path) -> AppResult<(ArchiveId, ArchiveInfo)> {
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
        let archive = Archive::open(path)?;
        let h = archive.header();
        let info = ArchiveInfo {
            path: path.display().to_string(),
            file_count: archive.file_count(),
            archive_length: h.archive_length,
            block_count: archive.block_count(),
            case_insensitive: h.case_insensitive,
            root_offset: h.root.offset,
            root_length: h.root.length,
        };
        let mut s = self.state();
        s.next = s
            .next
            .checked_add(1)
            .ok_or_else(|| AppError::new(ErrorKind::Internal, "archive ids exhausted"))?;
        let id = s.next;
        s.open.insert(
            id,
            Arc::new(Opened {
                archive,
                path: path.to_path_buf(),
                stamp,
            }),
        );
        Ok((id, info))
    }

    pub fn close(&self, id: ArchiveId) -> bool {
        self.state().open.remove(&id).is_some()
    }

    /// The archive `id`, after checking that its file still looks as it did when it
    /// was opened. A changed archive is closed and reported as `Changed`.
    pub fn get(&self, id: ArchiveId) -> AppResult<Arc<Opened>> {
        let opened = self.state().open.get(&id).cloned().ok_or_else(|| {
            AppError::new(
                ErrorKind::UnknownArchive,
                format!("archive {id} is not open"),
            )
        })?;
        if stamp(&opened.path).ok() != Some(opened.stamp) {
            self.close(id);
            return Err(AppError::new(
                ErrorKind::Changed,
                opened.path.display().to_string(),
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
        let (id, info) = r.open(&p).unwrap();
        assert_eq!(info.file_count, 1);
        assert!(!info.case_insensitive);
        assert_eq!(info.archive_length, std::fs::metadata(&p).unwrap().len());
        assert_eq!(
            r.get(id).unwrap().archive.get("x/a.txt").unwrap(),
            Some(&b"hello"[..])
        );
        let (id2, _) = r.open(&p).unwrap();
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
            r.open(&dir.path().join("nope.corfs")).unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_eq!(r.open(dir.path()).unwrap_err().kind, ErrorKind::NotAFile);
        let junk = dir.path().join("junk.corfs");
        std::fs::write(&junk, vec![7u8; 4096]).unwrap();
        assert_eq!(r.open(&junk).unwrap_err().kind, ErrorKind::Corrupt);
        let short = dir.path().join("short.corfs");
        std::fs::write(&short, b"tiny").unwrap();
        assert_eq!(r.open(&short).unwrap_err().kind, ErrorKind::Corrupt);
        // A valid archive with one flipped byte in its root table.
        let p = pack(dir.path(), "ok.corfs", &[("a", b"1")], false);
        let mut bytes = std::fs::read(&p).unwrap();
        let (id, info) = r.open(&p).unwrap();
        r.close(id);
        bytes[info.root_offset as usize] ^= 0xFF;
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(r.open(&p).unwrap_err().kind, ErrorKind::Corrupt);
    }

    #[test]
    fn a_changed_file_closes_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("a", b"1")], false);
        let r = Registry::default();
        let (id, _) = r.open(&p).unwrap();
        // Appending changes the length (mtime granularity alone could miss a fast write).
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut f, b"x").unwrap();
        drop(f);
        assert_eq!(r.get(id).err().unwrap().kind, ErrorKind::Changed);
        assert_eq!(r.get(id).err().unwrap().kind, ErrorKind::UnknownArchive);
    }
}
