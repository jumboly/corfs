//! Extracting with the app's cleanup rule (docs/viewer-plan.md §3 段階 2):
//!
//! `corfs::extract_dir_with_progress` never deletes anything; a cancelled or failed
//! extract leaves what it wrote. The app removes it **only if the output directory did
//! not exist before this extraction started**: then the app itself creates it (one
//! `create_dir`, not `create_dir_all`), remembers its path and identity (device and
//! inode on Unix) at that moment, and on cancel/failure removes that directory tree —
//! after checking, without following symlinks (`symlink_metadata`), that the path is
//! still a real directory with the same identity. If the directory pre-existed (it was
//! empty, as the library requires), or anything about it changed, nothing is deleted
//! and the user is told that partial files remain.
//!
//! `std::fs::remove_dir_all` does not follow symlinks inside the tree (it removes the
//! links themselves), and on Unix it opens each level relative to its parent, so a
//! symlink swapped in during removal is not followed either.

use crate::error::{AppError, AppResult, ErrorKind};
use corfs::{Archive, Progress};
use serde::Serialize;
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// What identifies a directory beyond its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn identity(m: &fs::Metadata) -> Identity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Identity {
            dev: m.dev(),
            ino: m.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        // No stable identity without opening a handle; the type checks below remain.
        let _ = m;
        Identity {}
    }
}

/// The output directory as this run created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub path: PathBuf,
    pub id: Identity,
}

/// What is at the output path when cleanup is considered (not following symlinks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    Missing,
    Symlink,
    Dir(Identity),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Remove,
    /// The directory existed before this run: never ours to delete.
    KeepPreexisting,
    /// Ours, but it is not the directory we created any more (replaced, a symlink, a
    /// file): leave it and tell the user.
    KeepChanged,
    /// Ours, and already gone.
    Nothing,
}

/// The cleanup rule as a pure function, so every case is tested.
pub fn decide(created: Option<&Created>, now: Now) -> Decision {
    let Some(c) = created else {
        return Decision::KeepPreexisting;
    };
    match now {
        Now::Missing => Decision::Nothing,
        Now::Dir(id) if id == c.id => Decision::Remove,
        Now::Dir(_) | Now::Symlink | Now::Other => Decision::KeepChanged,
    }
}

pub fn now_at(path: &Path) -> io::Result<Now> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Ok(Now::Symlink),
        Ok(m) if m.is_dir() => Ok(Now::Dir(identity(&m))),
        Ok(_) => Ok(Now::Other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Now::Missing),
        Err(e) => Err(e),
    }
}

/// Creates `out` if it does not exist yet and returns what was created; `None` when
/// something is already there (the library then checks that it is an empty directory).
pub fn prepare(out: &Path) -> AppResult<Option<Created>> {
    match fs::symlink_metadata(out) {
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err(out, e)),
    }
    match fs::create_dir(out) {
        Ok(()) => {}
        // Someone else made it in between: not ours.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
        Err(e) => return Err(io_err(out, e)),
    }
    // Read back at once; if it is not our plain directory now, treat it as not ours.
    match now_at(out) {
        Ok(Now::Dir(id)) => Ok(Some(Created {
            path: out.to_path_buf(),
            id,
        })),
        _ => Ok(None),
    }
}

fn io_err(p: &Path, e: io::Error) -> AppError {
    AppError::new(ErrorKind::Io, format!("{}: {e}", p.display()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "cleanup", content = "detail")]
pub enum Cleanup {
    /// The partial output was removed (the directory this run created).
    Removed,
    /// Partial files remain in a directory that existed before.
    KeptPreexisting,
    /// The directory changed during the run; left alone.
    KeptChanged,
    /// Removal was attempted and failed (with the reason); some files may remain.
    RemoveFailed(String),
    Nothing,
}

pub fn cleanup(created: Option<&Created>) -> Cleanup {
    let now = match created {
        None => Now::Other, // unused by `decide`
        Some(c) => match now_at(&c.path) {
            Ok(n) => n,
            Err(e) => return Cleanup::RemoveFailed(e.to_string()),
        },
    };
    match decide(created, now) {
        Decision::KeepPreexisting => Cleanup::KeptPreexisting,
        Decision::KeepChanged => Cleanup::KeptChanged,
        Decision::Nothing => Cleanup::Nothing,
        Decision::Remove => {
            let path = &created.expect("Remove implies created").path;
            match fs::remove_dir_all(path) {
                Ok(()) => Cleanup::Removed,
                Err(e) => Cleanup::RemoveFailed(e.to_string()),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    /// The output directory, for display.
    pub out: String,
    #[serde(flatten)]
    pub cleanup: Option<Cleanup>,
}

/// Extracts the subtree `dir` into `out` under the cleanup rule. Returns the file count,
/// or the error together with what was done about the partial output.
pub fn run(
    a: &Archive,
    dir: &str,
    out: &Path,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> (AppResult<u64>, Option<Cleanup>) {
    let created = match prepare(out) {
        Ok(c) => c,
        Err(e) => return (Err(e), None),
    };
    match corfs::extract_dir_with_progress(a, dir, out, progress) {
        Ok(n) => (Ok(n), None),
        Err(e) => {
            let e = AppError::from(e);
            // The library refused before writing (not empty, not a directory, a bad
            // `dir`): nothing of ours to report beyond the directory we may have made.
            (Err(e), Some(cleanup(created.as_ref())))
        }
    }
}

/// A new folder's name typed by the user: one component, not `.`/`..`, no separators.
pub fn check_child_name(name: &str) -> AppResult<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || name.trim() != name;
    if bad {
        return Err(AppError::new(
            ErrorKind::InvalidPath,
            format!("{name:?}: not a valid folder name"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::pack;

    fn id(n: u64) -> Identity {
        #[cfg(unix)]
        {
            Identity { dev: 1, ino: n }
        }
        #[cfg(not(unix))]
        {
            let _ = n;
            Identity {}
        }
    }

    #[test]
    fn decision_table() {
        let ours = Created {
            path: PathBuf::from("/x/out"),
            id: id(7),
        };
        // Pre-existing: never removed, whatever is there now.
        for now in [Now::Missing, Now::Symlink, Now::Dir(id(7)), Now::Other] {
            assert_eq!(decide(None, now), Decision::KeepPreexisting);
        }
        assert_eq!(decide(Some(&ours), Now::Dir(id(7))), Decision::Remove);
        assert_eq!(decide(Some(&ours), Now::Missing), Decision::Nothing);
        assert_eq!(decide(Some(&ours), Now::Symlink), Decision::KeepChanged);
        assert_eq!(decide(Some(&ours), Now::Other), Decision::KeepChanged);
        #[cfg(unix)]
        assert_eq!(
            decide(Some(&ours), Now::Dir(id(8))),
            Decision::KeepChanged,
            "another directory at the same path"
        );
    }

    #[test]
    fn child_names() {
        for ok in ["out", "地図 2", "a.b", ".hidden"] {
            assert!(check_child_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", " lead", "trail ", "x\0"] {
            assert!(check_child_name(bad).is_err(), "{bad:?}");
        }
    }

    fn files(n: usize) -> Vec<(String, Vec<u8>)> {
        (0..n)
            .map(|i| (format!("sub/d{}/f{i:03}.bin", i % 4), vec![i as u8; 3000]))
            .collect()
    }

    fn archive(dir: &Path, n: usize) -> Archive {
        let f = files(n);
        let refs: Vec<(&str, &[u8])> = f.iter().map(|(p, d)| (p.as_str(), d.as_slice())).collect();
        Archive::open_mapped(&pack(dir, "a.corfs", &refs, false)).unwrap()
    }

    /// Stops after `n` files.
    fn stop_after(n: u64) -> impl FnMut(&Progress<'_>) -> ControlFlow<()> {
        move |p| {
            if p.files >= n {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    fn count_files(p: &Path) -> usize {
        let mut n = 0;
        for e in fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                n += count_files(&e.path());
            } else {
                n += 1;
            }
        }
        n
    }

    #[test]
    fn whole_and_subtree_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let a = archive(dir.path(), 20);
        let out = dir.path().join("whole");
        let (r, c) = run(&a, "", &out, |_| ControlFlow::Continue(()));
        assert_eq!((r.unwrap(), c), (20, None));
        assert_eq!(
            fs::read(out.join("sub/d1/f005.bin")).unwrap(),
            vec![5u8; 3000]
        );
        let out = dir.path().join("part");
        let (r, _) = run(&a, "sub/d2", &out, |_| ControlFlow::Continue(()));
        assert_eq!(r.unwrap(), 5);
        assert_eq!(fs::read(out.join("f006.bin")).unwrap(), vec![6u8; 3000]);
        assert_eq!(count_files(&out), 5);
    }

    #[test]
    fn cancel_removes_a_directory_this_run_created() {
        let dir = tempfile::tempdir().unwrap();
        let a = archive(dir.path(), 40);
        for sub in ["", "sub/d1"] {
            let out = dir.path().join(format!("new-{}", sub.len()));
            let (r, c) = run(&a, sub, &out, stop_after(3));
            assert_eq!(r.unwrap_err().kind, ErrorKind::Cancelled);
            assert_eq!(c, Some(Cleanup::Removed));
            assert!(!out.exists(), "{sub:?}: removed");
        }
        // The parent and its other contents are untouched.
        assert!(dir.path().join("a.corfs").exists());
    }

    #[test]
    fn cancel_keeps_partial_files_in_a_directory_that_existed() {
        let dir = tempfile::tempdir().unwrap();
        let a = archive(dir.path(), 40);
        let out = dir.path().join("existing");
        fs::create_dir(&out).unwrap();
        let (r, c) = run(&a, "", &out, stop_after(3));
        assert_eq!(r.unwrap_err().kind, ErrorKind::Cancelled);
        assert_eq!(c, Some(Cleanup::KeptPreexisting));
        assert!(out.is_dir());
        assert!(count_files(&out) >= 3, "partial files remain");
    }

    #[test]
    fn a_refusal_before_writing_leaves_the_existing_directory_alone() {
        let dir = tempfile::tempdir().unwrap();
        let a = archive(dir.path(), 4);
        let out = dir.path().join("full");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("keep.txt"), b"mine").unwrap();
        let (r, c) = run(&a, "", &out, |_| ControlFlow::Continue(()));
        assert!(r.unwrap_err().message.contains("not empty"));
        assert_eq!(c, Some(Cleanup::KeptPreexisting));
        assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"mine");
        // A missing subtree is refused before `out` is written to; the directory this
        // run created for it is removed again.
        let out2 = dir.path().join("x");
        let (r, c) = run(&a, "no/such", &out2, |_| ControlFlow::Continue(()));
        assert!(r.is_err());
        assert_eq!(c, Some(Cleanup::Removed));
        assert!(!out2.exists());
    }

    /// The directory this run created is replaced by a symlink to another directory
    /// before cleanup: the link is not followed and nothing is deleted.
    #[cfg(unix)]
    #[test]
    fn a_symlink_swapped_in_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("precious.txt"), b"keep").unwrap();
        let out = dir.path().join("out");
        let created = prepare(&out).unwrap().expect("created");
        // Swap: our directory goes, a link to the victim takes its place.
        fs::remove_dir(&out).unwrap();
        std::os::unix::fs::symlink(&victim, &out).unwrap();
        assert_eq!(cleanup(Some(&created)), Cleanup::KeptChanged);
        assert_eq!(fs::read(victim.join("precious.txt")).unwrap(), b"keep");
        assert!(fs::symlink_metadata(&out).unwrap().file_type().is_symlink());
        // Swapped for another real directory: different inode, also kept.
        fs::remove_file(&out).unwrap();
        let created = prepare(&out).unwrap().expect("created");
        fs::remove_dir(&out).unwrap();
        let hold = dir.path().join("hold"); // keeps the old inode from being reused
        fs::create_dir(&hold).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(out.join("theirs.txt"), b"x").unwrap();
        if now_at(&out).unwrap() != Now::Dir(created.id) {
            assert_eq!(cleanup(Some(&created)), Cleanup::KeptChanged);
            assert!(out.join("theirs.txt").exists());
        }
    }

    /// A symlink inside the partial output is removed as a link; its target survives.
    #[cfg(unix)]
    #[test]
    fn removal_does_not_follow_links_inside() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("precious.txt"), b"keep").unwrap();
        let out = dir.path().join("out");
        let created = prepare(&out).unwrap().unwrap();
        std::os::unix::fs::symlink(&victim, out.join("link")).unwrap();
        assert_eq!(cleanup(Some(&created)), Cleanup::Removed);
        assert!(!out.exists());
        assert_eq!(fs::read(victim.join("precious.txt")).unwrap(), b"keep");
    }

    #[test]
    fn prepare_only_claims_what_it_creates() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("e");
        fs::create_dir(&existing).unwrap();
        assert_eq!(prepare(&existing).unwrap(), None);
        let file = dir.path().join("f");
        fs::write(&file, b"").unwrap();
        assert_eq!(prepare(&file).unwrap(), None);
        // The parent must exist: no `create_dir_all` of directories we would not track.
        let deep = dir.path().join("no/such/out");
        assert_eq!(prepare(&deep).unwrap_err().kind, ErrorKind::Io);
        assert!(!dir.path().join("no").exists());
    }
}
