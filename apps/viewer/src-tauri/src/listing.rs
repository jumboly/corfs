//! Directory paging on top of `Archive::for_each_dir_entry`: a page is read with an
//! early stop, so a directory with millions of entries is never materialised.

use crate::error::{AppError, AppResult, ErrorKind};
use corfs::{Archive, Metadata};
use serde::{Deserialize, Serialize};
use std::ops::ControlFlow;

/// Upper bound on one page whatever the UI asks for: a page is built in memory and
/// sent as JSON, so its size must not depend on the directory.
pub const MAX_LIMIT: usize = 1000;

/// Where a page ends: the last entry it returned. Opaque to the UI, which only hands
/// it back. Names are as spelled in the archive; lookups fold them where needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub name: String,
    pub dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    pub name: String,
    pub kind: Kind,
    /// `None` for a directory.
    pub len: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Page {
    pub entries: Vec<Item>,
    /// `None` when the directory has no more entries.
    pub next: Option<Cursor>,
}

/// Validates a path from the UI or a URL (spec §6.1); `""` is the root.
pub fn check_path(path: &str) -> AppResult<()> {
    if path.is_empty() {
        return Ok(());
    }
    corfs_core::validate_path(path.as_bytes())
        .map_err(|e| AppError::new(ErrorKind::InvalidPath, e.to_string()))
}

/// Up to `limit` (capped to [`MAX_LIMIT`]) children of `dir` after `after`, in key
/// order (files, then subdirectories; spec §6.2). With `dirs_only`, files are skipped,
/// which is what the directory tree needs.
pub fn list_dir(
    a: &Archive,
    dir: &str,
    after: Option<&Cursor>,
    limit: usize,
    dirs_only: bool,
) -> AppResult<Page> {
    check_path(dir)?;
    // `for_each_dir_entry` lists a missing directory as empty; the UI must be able to
    // tell "empty" from "not there".
    match a.metadata(dir)? {
        None => return Err(AppError::new(ErrorKind::NotFound, dir)),
        Some(Metadata::File { .. }) => return Err(AppError::new(ErrorKind::NotADirectory, dir)),
        Some(Metadata::Dir) => {}
    }
    let limit = limit.clamp(1, MAX_LIMIT);
    let ci = a.header().case_insensitive;
    let after = match after {
        Some(c) => Some((
            c.name.as_str(),
            if c.dir { Metadata::Dir } else { file_kind() },
        )),
        // Resuming "after the directory named ''" skips every file without reading
        // them, because in key order no subdirectory name sorts before ''. That holds
        // only in a case-sensitive archive: with case folding, a name's key ends in
        // 0xFE and '' would sort after every name (spec §6.4). There the files are
        // scanned and dropped below; the corfs API has no "subdirectories only" start.
        None if dirs_only && !ci => Some(("", Metadata::Dir)),
        None => None,
    };
    let mut entries = Vec::new();
    let flow = a.for_each_dir_entry(dir, after, |name, m| {
        let (kind, len) = match m {
            Metadata::File { .. } if dirs_only => return ControlFlow::Continue(()),
            Metadata::File { len } => (Kind::File, Some(len)),
            Metadata::Dir => (Kind::Dir, None),
        };
        // One entry past the page tells whether there is a next page; it is read
        // again as the first entry of that page.
        if entries.len() == limit {
            return ControlFlow::Break(());
        }
        entries.push(Item {
            name: name.to_owned(),
            kind,
            len,
        });
        ControlFlow::Continue(())
    })?;
    let next = match flow {
        ControlFlow::Break(()) => entries.last().map(|e| Cursor {
            name: e.name.clone(),
            dir: e.kind == Kind::Dir,
        }),
        ControlFlow::Continue(()) => None,
    };
    Ok(Page { entries, next })
}

fn file_kind() -> Metadata {
    // `for_each_dir_entry` ignores a file cursor's length.
    Metadata::File { len: 0 }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stat {
    pub kind: Kind,
    pub len: Option<u64>,
}

/// File or directory at `path` (any ASCII case in a case-insensitive archive).
pub fn stat(a: &Archive, path: &str) -> AppResult<Stat> {
    check_path(path)?;
    match a.metadata(path)? {
        Some(Metadata::File { len }) => Ok(Stat {
            kind: Kind::File,
            len: Some(len),
        }),
        Some(Metadata::Dir) => Ok(Stat {
            kind: Kind::Dir,
            len: None,
        }),
        None => Err(AppError::new(ErrorKind::NotFound, path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{pack, pack_with};

    /// Every page of `dir` with `limit`, concatenated.
    fn all(a: &Archive, dir: &str, limit: usize, dirs_only: bool) -> Vec<Item> {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let p = list_dir(a, dir, after.as_ref(), limit, dirs_only).unwrap();
            assert!(p.entries.len() <= limit);
            out.extend(p.entries);
            match p.next {
                Some(c) => after = Some(c),
                None => return out,
            }
        }
    }

    fn big(ci: bool) -> (tempfile::TempDir, Archive, Vec<Item>) {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..300).map(|i| format!("big/F{i:04}.txt")).collect();
        let dirs: Vec<String> = (0..40).map(|i| format!("big/Sub{i:03}")).collect();
        let mut files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        // A subdirectory with content and one empty one, plus a file named like a dir.
        files.push(("big/Sub000/inner.txt", b"inner"));
        files.push(("top.txt", b"top"));
        let dir_refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let p = pack_with(dir.path(), "big.corfs", &files, &dir_refs, ci);
        let a = Archive::open(&p).unwrap();
        assert!(
            a.block_count() > 20,
            "test needs many blocks, got {}",
            a.block_count()
        );
        let expect = a
            .read_dir("big")
            .unwrap()
            .into_iter()
            .map(|e| Item {
                name: e.name,
                kind: if e.kind == Metadata::Dir {
                    Kind::Dir
                } else {
                    Kind::File
                },
                len: match e.kind {
                    Metadata::File { len } => Some(len),
                    Metadata::Dir => None,
                },
            })
            .collect::<Vec<_>>();
        assert_eq!(expect.len(), 340);
        (dir, a, expect)
    }

    #[test]
    fn pages_concatenate_to_the_full_listing() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            for limit in [1, 7, 299, 300, 301, 340, 1000] {
                assert_eq!(
                    all(&a, "big", limit, false),
                    expect,
                    "ci={ci} limit={limit}"
                );
            }
            // Files first, then directories (spec §6.2).
            let first_dir = expect.iter().position(|e| e.kind == Kind::Dir).unwrap();
            assert_eq!(first_dir, 300);
            assert!(expect[first_dir..].iter().all(|e| e.kind == Kind::Dir));
        }
    }

    #[test]
    fn resuming_after_every_position() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            for (i, e) in expect.iter().enumerate() {
                let c = Cursor {
                    name: e.name.clone(),
                    dir: e.kind == Kind::Dir,
                };
                let p = list_dir(&a, "big", Some(&c), 3, false).unwrap();
                let want: Vec<_> = expect[i + 1..].iter().take(3).cloned().collect();
                assert_eq!(p.entries, want, "ci={ci} after #{i} {}", e.name);
                assert_eq!(
                    p.next.is_some(),
                    i + 1 + 3 < expect.len(),
                    "next after #{i}"
                );
                // The cursor survives a JSON round trip unchanged (it goes to the UI).
                if let Some(n) = p.next {
                    let back: Cursor =
                        serde_json::from_str(&serde_json::to_string(&n).unwrap()).unwrap();
                    assert_eq!(back, n);
                }
            }
        }
    }

    #[test]
    fn dirs_only_skips_files() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            let dirs: Vec<_> = expect
                .iter()
                .filter(|e| e.kind == Kind::Dir)
                .cloned()
                .collect();
            for limit in [1, 5, 40, 1000] {
                assert_eq!(all(&a, "big", limit, true), dirs, "ci={ci} limit={limit}");
            }
        }
    }

    #[test]
    fn empty_missing_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack_with(dir.path(), "a.corfs", &[("f.txt", b"x")], &["empty"], false);
        let a = Archive::open(&p).unwrap();
        let p = list_dir(&a, "empty", None, 10, false).unwrap();
        assert_eq!(
            p,
            Page {
                entries: vec![],
                next: None
            }
        );
        assert_eq!(
            list_dir(&a, "nope", None, 10, false).unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            list_dir(&a, "f.txt", None, 10, false).unwrap_err().kind,
            ErrorKind::NotADirectory
        );
        assert_eq!(
            list_dir(&a, "a/../b", None, 10, false).unwrap_err().kind,
            ErrorKind::InvalidPath
        );
        assert_eq!(
            list_dir(&a, "/abs", None, 10, false).unwrap_err().kind,
            ErrorKind::InvalidPath
        );
        // Root: the file, then the directory.
        let root = list_dir(&a, "", None, 10, false).unwrap();
        let names: Vec<_> = root
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind))
            .collect();
        assert_eq!(names, [("f.txt", Kind::File), ("empty", Kind::Dir)]);
    }

    #[test]
    fn limit_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..1100).map(|i| format!("{i:05}")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let p = pack(dir.path(), "a.corfs", &files, false);
        let a = Archive::open(&p).unwrap();
        let p = list_dir(&a, "", None, usize::MAX, false).unwrap();
        assert_eq!(p.entries.len(), MAX_LIMIT);
        assert!(p.next.is_some());
        let p = list_dir(&a, "", None, 0, false).unwrap();
        assert_eq!(p.entries.len(), 1, "a zero limit still makes progress");
    }

    #[test]
    fn case_insensitive_lookups_keep_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(
            dir.path(),
            "ci.corfs",
            &[("Map/ROADS.SHP", b"r"), ("Map/a.txt", b"a")],
            true,
        );
        let a = Archive::open(&p).unwrap();
        let root = list_dir(&a, "", None, 10, false).unwrap();
        assert_eq!(root.entries[0].name, "Map");
        let m = list_dir(&a, "MAP", None, 10, false).unwrap();
        let names: Vec<_> = m.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "ROADS.SHP"]);
        assert_eq!(
            stat(&a, "map/roads.shp").unwrap(),
            Stat {
                kind: Kind::File,
                len: Some(1)
            }
        );
        assert_eq!(stat(&a, "mAp").unwrap().kind, Kind::Dir);
        // Resuming from a cursor in any spelling.
        let c = Cursor {
            name: "A.TXT".into(),
            dir: false,
        };
        let rest = list_dir(&a, "map", Some(&c), 10, false).unwrap();
        assert_eq!(rest.entries.len(), 1);
        assert_eq!(rest.entries[0].name, "ROADS.SHP");
    }

    /// Flips each byte of a small archive in turn: every operation the UI performs must
    /// return (an error is fine), never panic.
    #[test]
    fn corrupt_bytes_give_errors_not_panics() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack_with(
            dir.path(),
            "a.corfs",
            &[("a.txt", b"aaaa"), ("d/b.png", b"bbbb"), ("d/e/c", b"cc")],
            &["empty"],
            false,
        );
        let good = std::fs::read(&p).unwrap();
        let bad = dir.path().join("bad.corfs");
        let mut corrupt_seen = false;
        for i in 0..good.len() {
            let mut bytes = good.clone();
            bytes[i] ^= 0x5A;
            std::fs::write(&bad, &bytes).unwrap();
            let r = crate::error::guard(|| {
                let a = match Archive::open(&bad) {
                    Ok(a) => a,
                    Err(e) => {
                        let e: AppError = e.into();
                        corrupt_seen |= e.kind == ErrorKind::Corrupt;
                        return Ok(());
                    }
                };
                for d in ["", "d", "d/e", "empty"] {
                    let _ = list_dir(&a, d, None, 2, false);
                    let _ = list_dir(&a, d, None, 2, true);
                }
                for f in ["a.txt", "d/b.png", "d/e/c", "d", "nope"] {
                    let _ = stat(&a, f);
                    let _ = a.get(f);
                }
                Ok(())
            });
            assert!(r.is_ok(), "byte {i}: {r:?}");
        }
        assert!(corrupt_seen);
    }

    #[test]
    fn japanese_names() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(
            dir.path(),
            "j.corfs",
            &[("地図/東京.txt", "とうきょう".as_bytes())],
            false,
        );
        let a = Archive::open(&p).unwrap();
        let l = list_dir(&a, "地図", None, 10, false).unwrap();
        assert_eq!(l.entries[0].name, "東京.txt");
        assert_eq!(stat(&a, "地図/東京.txt").unwrap().len, Some(15));
        assert_eq!(
            stat(&a, "地図/大阪.txt").unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_eq!(stat(&a, "").unwrap().kind, Kind::Dir);
    }
}
