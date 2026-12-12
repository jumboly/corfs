//! Directory paging on top of `Archive::for_each_dir_entry_by_kind`: a page is read
//! with an early stop, so a directory with millions of entries is never materialised.
//!
//! Order: folders first, then files, each group in key order (spec §6.2). The two
//! groups are separate ranges of the index, so the order costs nothing: a listing reads
//! the folder range, then the file range. (Small directories are additionally sorted,
//! see `sorted`; this module is the order every directory can afford.)

use crate::error::{AppError, AppResult, ErrorKind};
use crate::natural;
use crate::sorted::starts_with_ignore_ascii_case;
use crate::source::Source;
use corfs::{Found, ListKinds, Metadata};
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

impl Item {
    pub fn new(name: &str, m: Metadata) -> Item {
        let (kind, len) = match m {
            Metadata::File { len } => (Kind::File, Some(len)),
            Metadata::Dir => (Kind::Dir, None),
        };
        Item {
            name: name.to_owned(),
            kind,
            len,
        }
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            name: self.name.clone(),
            dir: self.kind == Kind::Dir,
        }
    }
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

/// `for_each_dir_entry` lists a missing directory as empty; the UI must be able to
/// tell "empty" from "not there".
pub fn ensure_dir(a: &Source, dir: &str) -> AppResult<()> {
    dir_check(a.metadata(dir)?, dir)
}

/// [`ensure_dir`] for what `metadata(dir)` returned (for callers holding a local
/// `Archive`, such as the search).
pub fn dir_check(found: Option<Metadata>, dir: &str) -> AppResult<()> {
    match found {
        None => Err(AppError::new(ErrorKind::NotFound, dir)),
        Some(Metadata::File { .. }) => Err(AppError::new(ErrorKind::NotADirectory, dir)),
        Some(Metadata::Dir) => Ok(()),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn file_kind() -> Metadata {
    // `for_each_dir_entry` ignores a file cursor's length.
    Metadata::File { len: 0 }
}

/// Up to `limit` (capped to [`MAX_LIMIT`]) children of `dir` after `after`: folders,
/// then files. With `dirs_only` the file range is not read at all (the tree).
pub fn list_dir(
    a: &Source,
    dir: &str,
    after: Option<&Cursor>,
    limit: usize,
    dirs_only: bool,
) -> AppResult<Page> {
    check_path(dir)?;
    ensure_dir(a, dir)?;
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut entries: Vec<Item> = Vec::new();
    let mut take = |name: &str, m: Metadata| {
        // One entry past the page tells whether there is a next page; it is read
        // again as the first entry of that page.
        if entries.len() == limit {
            return ControlFlow::Break(());
        }
        entries.push(Item::new(name, m));
        ControlFlow::Continue(())
    };
    let mut flow = ControlFlow::Continue(());
    // After a file, every folder has been listed already.
    if !after.is_some_and(|c| !c.dir) {
        let from = after.map(|c| (c.name.as_str(), Metadata::Dir));
        flow = a.for_each_dir_entry_by_kind(dir, ListKinds::Dirs, from, &mut take)?;
    }
    if flow.is_continue() && !dirs_only {
        // Coming from the folder range the files start at their beginning.
        let from = after
            .filter(|c| !c.dir)
            .map(|c| (c.name.as_str(), file_kind()));
        flow = a.for_each_dir_entry_by_kind(dir, ListKinds::Files, from, &mut take)?;
    }
    let next = match flow {
        ControlFlow::Break(()) => entries.last().map(Item::cursor),
        ControlFlow::Continue(()) => None,
    };
    // The tree reads folders a page at a time. When a directory's folders all fit in
    // the first page they are shown in the list's default (natural) order, so the
    // tree and the list agree; a longer listing stays in key order, which is the only
    // order that can be paged without reading everything first.
    if dirs_only && after.is_none() && next.is_none() {
        entries.sort_by(|x, y| natural::compare(&x.name, &y.name));
    }
    Ok(Page { entries, next })
}

/// The first entry of `kind` in `dir`, in key order, whose name starts with `prefix`
/// (ASCII case ignored in a case-insensitive archive, exact bytes otherwise): one
/// positioned listing, plus one lookup in a case-sensitive archive, whatever the size
/// of the directory.
///
/// How the start is derived from the listing cursor. `for_each_dir_entry_by_kind`
/// resumes "after every key of name `n`", i.e. at the smallest key greater than
/// `n + 0x00` (case-sensitive) or `fold(n) + FE FF` (case-insensitive, spec §6.4).
/// Within one kind, the names starting with `p` are exactly the keys starting with
/// `p` (folded `p`), a contiguous run; the first of them is the first key ≥ `p`.
/// - Case-sensitive: with `n = p` the listing starts at the first key > `p`, which
///   is the answer unless `p` itself is a name (nothing lies between `p` and
///   `p + 0x00`). So `p` is looked up first.
/// - Case-insensitive: the exact name `p` sorts *after* the longer names starting with
///   `p` (its key continues with `FE`), so `n = p` would skip the whole run. Instead
///   `n` is `fold(p)` with its last character `c` replaced by the character just before
///   it, `c'`. Every key from `fold(n) + FE FF` up to `fold(p)` would have to continue
///   `fold(n)` with a byte above `FE` (impossible: `FF` is not in UTF-8 and the spelling
///   after `FE` is UTF-8), or start with a character strictly between `c'` and `c`
///   (none exists; UTF-8 byte order is code point order). Two adjustments keep that
///   true: before U+E000 comes U+D7FF (no surrogates in a `str`), and if `c'` is
///   `A`-`Z` it is replaced by `@`, because folded keys never contain `A`-`Z` while
///   `fold` would turn `c'` into a lower-case letter far above `c`.
pub fn seek(a: &Source, dir: &str, kind: Kind, prefix: &str) -> AppResult<Option<Item>> {
    check_path(dir)?;
    if prefix.is_empty() || prefix.contains(['/', '\0']) {
        return Ok(None);
    }
    let ci = a.header().case_insensitive;
    let kinds = match kind {
        Kind::File => ListKinds::Files,
        Kind::Dir => ListKinds::Dirs,
    };
    let cursor_kind = match kind {
        Kind::File => file_kind(),
        Kind::Dir => Metadata::Dir,
    };
    let first_after = |n: &str| -> AppResult<Option<Item>> {
        let mut hit = None;
        let _stopped =
            a.for_each_dir_entry_by_kind(dir, kinds, Some((n, cursor_kind)), |name, m| {
                hit = Some(Item::new(name, m));
                ControlFlow::Break(())
            })?;
        Ok(hit)
    };
    if ci {
        let n = before(&prefix.to_ascii_lowercase());
        let hit = first_after(&n)?;
        return Ok(hit.filter(|h| starts_with_ignore_ascii_case(&h.name, prefix)));
    }
    let own = join(dir, prefix);
    if corfs_core::validate_path(own.as_bytes()).is_ok() {
        match (a.metadata(&own)?, kind) {
            (Some(m @ Metadata::File { .. }), Kind::File)
            | (Some(m @ Metadata::Dir), Kind::Dir) => {
                return Ok(Some(Item::new(prefix, m)));
            }
            _ => {}
        }
    }
    let hit = first_after(prefix)?;
    Ok(hit.filter(|h| h.name.starts_with(prefix)))
}

/// `p` with its last character replaced by the one just before it (see [`seek`]).
fn before(p: &str) -> String {
    let mut s = p.to_owned();
    let Some(c) = s.pop() else { return s };
    let prev = match c {
        '\u{E000}' => '\u{D7FF}',
        _ => char::from_u32(u32::from(c).saturating_sub(1)).unwrap_or('\0'),
    };
    s.push(if prev.is_ascii_uppercase() { '@' } else { prev });
    s
}

/// A page that starts at `hit` (inclusive) and continues in list order. This is how
/// the UI shows an entry deep inside a huge directory without counting the entries
/// before it: the list is re-anchored there.
pub fn page_from(a: &Source, dir: &str, hit: Item, limit: usize) -> AppResult<Page> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut page = if limit > 1 {
        list_dir(a, dir, Some(&hit.cursor()), limit - 1, false)?
    } else {
        Page {
            entries: Vec::new(),
            next: Some(hit.cursor()),
        }
    };
    page.entries.insert(0, hit);
    if limit == 1 && page.next.is_some() {
        // Whether anything follows is only known by asking.
        let more = list_dir(a, dir, page.next.as_ref(), 1, false)?;
        if more.entries.is_empty() {
            page.next = None;
        }
    }
    Ok(page)
}

/// The entry named `name` in `dir` (any ASCII case in a case-insensitive archive),
/// with its stored spelling.
pub fn child(a: &Source, dir: &str, name: &str) -> AppResult<Option<Item>> {
    if name.is_empty() || name.contains('/') {
        return Ok(None);
    }
    let path = join(dir, name);
    if corfs_core::validate_path(path.as_bytes()).is_err() {
        return Ok(None);
    }
    Ok(a.lookup(&path)?.map(|f| {
        let stored = f.path().rsplit('/').next().unwrap_or(name).to_owned();
        match f {
            Found::File { extent, .. } => Item {
                name: stored,
                kind: Kind::File,
                len: Some(extent.length),
            },
            Found::Dir { .. } => Item {
                name: stored,
                kind: Kind::Dir,
                len: None,
            },
        }
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stat {
    pub kind: Kind,
    /// As stored in the archive (the spelling the user typed may differ in a
    /// case-insensitive archive).
    pub path: String,
    pub len: Option<u64>,
    /// File data position and checksum; `None` for a directory.
    pub offset: Option<u64>,
    pub crc32c: Option<u32>,
}

/// File or directory at `path` (any ASCII case in a case-insensitive archive).
pub fn stat(a: &Source, path: &str) -> AppResult<Stat> {
    check_path(path)?;
    match a.lookup(path)? {
        Some(Found::File { path, extent }) => Ok(Stat {
            kind: Kind::File,
            path,
            len: Some(extent.length),
            offset: Some(extent.offset),
            crc32c: Some(extent.crc32c),
        }),
        Some(Found::Dir { path }) => Ok(Stat {
            kind: Kind::Dir,
            path,
            len: None,
            offset: None,
            crc32c: None,
        }),
        None => Err(AppError::new(ErrorKind::NotFound, path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{pack, pack_with, write_entries};
    use corfs::Archive;

    /// Every page of `dir` with `limit`, concatenated.
    fn all(a: &Source, dir: &str, limit: usize, dirs_only: bool) -> Vec<Item> {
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

    /// Folders then files, each in key order, from the library's own full listing.
    fn expected(a: &Archive, dir: &str) -> Vec<Item> {
        let all: Vec<Item> = a
            .read_dir(dir)
            .unwrap()
            .into_iter()
            .map(|e| Item::new(&e.name, e.kind))
            .collect();
        let (mut dirs, files): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|e| e.kind == Kind::Dir);
        dirs.extend(files);
        dirs
    }

    /// Mixed-case names (both `a` and `A` in a case-sensitive archive), names that
    /// prefix each other (the case-insensitive `ab` before `a` order), Japanese names,
    /// characters around the folding boundary, many index blocks.
    fn big(ci: bool) -> (tempfile::TempDir, Source, Vec<Item>) {
        let dir = tempfile::tempdir().unwrap();
        let mut files: Vec<String> = (0..300).map(|i| format!("big/F{i:04}.txt")).collect();
        let extra_cs = [
            "big/a", "big/A", "big/ab", "big/aB1", "big/Z", "big/[x", "big/@x",
        ];
        let extra_ci = ["big/a", "big/ab", "big/aB1", "big/Z", "big/[x", "big/@x"];
        let extra: &[&str] = if ci { &extra_ci } else { &extra_cs };
        files.extend(extra.iter().map(|s| s.to_string()));
        for s in [
            "東京.txt",
            "東京駅.txt",
            "\u{D7FF}x",
            "\u{E000}y",
            "z\u{E000}",
        ] {
            files.push(format!("big/{s}"));
        }
        let mut dirs: Vec<String> = (0..40).map(|i| format!("big/Sub{i:03}")).collect();
        dirs.extend(["big/m", "big/mm", "big/Mz", "big/日本"].map(String::from));
        // A subdirectory with content (its keys sit between the two ranges) and a file
        // elsewhere.
        files.push("big/Sub000/inner.txt".into());
        files.push("top.txt".into());
        let f: Vec<&str> = files.iter().map(String::as_str).collect();
        let d: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let p = write_entries(dir.path(), "big.corfs", &f, &d, ci, 256);
        let raw = Archive::open(&p).unwrap();
        assert!(
            raw.block_count() > 20,
            "test needs many blocks, got {}",
            raw.block_count()
        );
        let expect = expected(&raw, "big");
        let a = Source::from(raw);
        assert_eq!(expect.len(), 300 + extra.len() + 5 + 44);
        (dir, a, expect)
    }

    #[test]
    fn pages_concatenate_to_folders_then_files() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            let first_file = expect.iter().position(|e| e.kind == Kind::File).unwrap();
            assert_eq!(first_file, 44);
            assert!(expect[first_file..].iter().all(|e| e.kind == Kind::File));
            for limit in [1, 7, 43, 44, 45, 300, 1000] {
                assert_eq!(
                    all(&a, "big", limit, false),
                    expect,
                    "ci={ci} limit={limit}"
                );
            }
        }
    }

    #[test]
    fn resuming_after_every_position() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            for (i, e) in expect.iter().enumerate() {
                let c = e.cursor();
                for limit in [1, 3] {
                    let p = list_dir(&a, "big", Some(&c), limit, false).unwrap();
                    let want: Vec<_> = expect[i + 1..].iter().take(limit).cloned().collect();
                    assert_eq!(p.entries, want, "ci={ci} after #{i} {}", e.name);
                    assert_eq!(
                        p.next.is_some(),
                        i + 1 + limit < expect.len(),
                        "next after #{i}"
                    );
                    if let Some(n) = p.next {
                        // The cursor survives a JSON round trip (it goes to the UI).
                        let back: Cursor =
                            serde_json::from_str(&serde_json::to_string(&n).unwrap()).unwrap();
                        assert_eq!(back, n);
                    }
                }
                // Anchored pages start exactly at the entry.
                let p = page_from(&a, "big", e.clone(), 4).unwrap();
                let want: Vec<_> = expect[i..].iter().take(4).cloned().collect();
                assert_eq!(p.entries, want, "ci={ci} from #{i}");
                assert_eq!(p.next.is_some(), i + 4 < expect.len());
                let p = page_from(&a, "big", e.clone(), 1).unwrap();
                assert_eq!(p.entries, std::slice::from_ref(e));
                assert_eq!(
                    p.next.is_some(),
                    i + 1 < expect.len(),
                    "ci={ci} from #{i} limit 1"
                );
            }
        }
    }

    #[test]
    fn dirs_only_reads_folders() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            let dirs: Vec<_> = expect
                .iter()
                .filter(|e| e.kind == Kind::Dir)
                .cloned()
                .collect();
            for limit in [1, 5, 43] {
                assert_eq!(all(&a, "big", limit, true), dirs, "ci={ci} limit={limit}");
            }
            // All in one page: natural order instead (as the list's default).
            let mut natural_dirs = dirs.clone();
            natural_dirs.sort_by(|x, y| natural::compare(&x.name, &y.name));
            assert_eq!(all(&a, "big", 1000, true), natural_dirs);
        }
    }

    /// Brute force: the first entry of `kind` in key order whose name starts with `p`.
    fn first_with_prefix(expect: &[Item], kind: Kind, p: &str, ci: bool) -> Option<Item> {
        expect
            .iter()
            .filter(|e| e.kind == kind)
            .find(|e| {
                if ci {
                    starts_with_ignore_ascii_case(&e.name, p)
                } else {
                    e.name.starts_with(p)
                }
            })
            .cloned()
    }

    #[test]
    fn prefix_seek_matches_a_scan() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            let mut prefixes: Vec<String> = Vec::new();
            for e in &expect {
                let mut p = String::new();
                for c in e.name.chars() {
                    p.push(c);
                    prefixes.push(p.clone());
                    prefixes.push(p.to_ascii_uppercase());
                }
            }
            for p in [
                "",
                "a",
                "A",
                "aB",
                "AB1",
                "b",
                "Z",
                "z",
                "[",
                "@",
                "`",
                "{",
                "\u{7F}",
                "F01",
                "f0299",
                "F0300",
                "F9",
                "Sub",
                "sub04",
                "東",
                "東京",
                "東京駅x",
                "西",
                "\u{D7FF}",
                "\u{E000}",
                "z\u{E000}",
                "z\u{D7FF}",
                "~",
                ".",
                "..",
                "a/b",
                "m",
                "M",
                "mz",
                "\u{10FFFF}",
            ] {
                prefixes.push(p.into());
            }
            for p in &prefixes {
                for kind in [Kind::Dir, Kind::File] {
                    assert_eq!(
                        seek(&a, "big", kind, p).unwrap(),
                        if p.is_empty() || p.contains('/') {
                            None
                        } else {
                            first_with_prefix(&expect, kind, p, ci)
                        },
                        "ci={ci} kind={kind:?} prefix={p:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn cursor_before_a_prefix() {
        assert_eq!(before("ab"), "aa");
        assert_eq!(before("a"), "`");
        assert_eq!(before("["), "@", "Z would fold to z");
        assert_eq!(before("x\u{E000}"), "x\u{D7FF}");
        assert_eq!(before("東"), "\u{6770}");
        assert_eq!(before("\u{1}"), "\0");
    }

    #[test]
    fn child_finds_any_spelling() {
        for ci in [false, true] {
            let (_d, a, expect) = big(ci);
            for e in &expect {
                assert_eq!(child(&a, "big", &e.name).unwrap().as_ref(), Some(e));
                let upper = e.name.to_ascii_uppercase();
                let got = child(&a, "big", &upper).unwrap();
                if ci {
                    assert_eq!(got.as_ref(), Some(e), "{upper}");
                } else if upper != e.name {
                    assert_ne!(got.as_ref(), Some(e));
                }
            }
            assert_eq!(child(&a, "big", "nope").unwrap(), None);
            assert_eq!(child(&a, "big", "..").unwrap(), None);
            assert_eq!(child(&a, "big", "").unwrap(), None);
        }
    }

    #[test]
    fn empty_missing_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack_with(dir.path(), "a.corfs", &[("f.txt", b"x")], &["empty"], false);
        let a = Source::from(Archive::open(&p).unwrap());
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
        // Root: the directory, then the file.
        let root = list_dir(&a, "", None, 10, false).unwrap();
        let names: Vec<_> = root
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind))
            .collect();
        assert_eq!(names, [("empty", Kind::Dir), ("f.txt", Kind::File)]);
    }

    #[test]
    fn limit_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..1100).map(|i| format!("{i:05}")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let p = pack(dir.path(), "a.corfs", &files, false);
        let a = Source::from(Archive::open(&p).unwrap());
        let p = list_dir(&a, "", None, usize::MAX, false).unwrap();
        assert_eq!(p.entries.len(), MAX_LIMIT);
        assert!(p.next.is_some());
        let p = list_dir(&a, "", None, 0, false).unwrap();
        assert_eq!(p.entries.len(), 1, "a zero limit still makes progress");
    }

    #[test]
    fn stat_gives_stored_spelling_offset_and_crc() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(
            dir.path(),
            "ci.corfs",
            &[("Map/ROADS.SHP", b"roads"), ("Map/a.txt", b"a")],
            true,
        );
        let a = Source::from(Archive::open(&p).unwrap());
        let s = stat(&a, "map/roads.shp").unwrap();
        assert_eq!(s.kind, Kind::File);
        assert_eq!(s.path, "Map/ROADS.SHP");
        assert_eq!(s.len, Some(5));
        let bytes = std::fs::read(&p).unwrap();
        let off = s.offset.unwrap() as usize;
        assert_eq!(&bytes[off..off + 5], b"roads");
        assert_eq!(s.crc32c, Some(crc32c_of(b"roads")));
        let d = stat(&a, "mAp").unwrap();
        assert_eq!(
            (d.kind, d.path.as_str(), d.offset),
            (Kind::Dir, "Map", None)
        );
        assert_eq!(stat(&a, "").unwrap().kind, Kind::Dir);
        assert_eq!(stat(&a, "map/nope").unwrap_err().kind, ErrorKind::NotFound);
        // Resuming from a cursor in any spelling.
        let c = Cursor {
            name: "A.TXT".into(),
            dir: false,
        };
        let rest = list_dir(&a, "map", Some(&c), 10, false).unwrap();
        assert_eq!(rest.entries.len(), 1);
        assert_eq!(rest.entries[0].name, "ROADS.SHP");
    }

    /// CRC-32C (Castagnoli), bitwise; only to check what the archive reports.
    fn crc32c_of(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0x82F6_3B78
                } else {
                    crc >> 1
                };
            }
        }
        !crc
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
                    Ok(a) => Source::from(a),
                    Err(e) => {
                        let e: AppError = e.into();
                        corrupt_seen |= e.kind == ErrorKind::Corrupt;
                        return Ok(());
                    }
                };
                for d in ["", "d", "d/e", "empty"] {
                    let _ = list_dir(&a, d, None, 2, false);
                    let _ = list_dir(&a, d, None, 2, true);
                    let _ = seek(&a, d, Kind::File, "b");
                    let _ = seek(&a, d, Kind::Dir, "e");
                    let _ = crate::sorted::load(&a, d, 10);
                }
                for f in ["a.txt", "d/b.png", "d/e/c", "d", "nope"] {
                    let _ = stat(&a, f);
                    let _ = a.open(f).map(|b| b.map(|b| b.read(0, 64)));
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
        let a = Source::from(Archive::open(&p).unwrap());
        let l = list_dir(&a, "地図", None, 10, false).unwrap();
        assert_eq!(l.entries[0].name, "東京.txt");
        assert_eq!(stat(&a, "地図/東京.txt").unwrap().len, Some(15));
        assert_eq!(
            stat(&a, "地図/大阪.txt").unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            seek(&a, "地図", Kind::File, "東").unwrap().unwrap().name,
            "東京.txt"
        );
    }
}
