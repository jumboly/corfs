//! The directory rules of spec §6.3 over entries arriving in key order, shared by the
//! writer (which derives directory entries from it), `verify` (which checks them) and
//! `extract` (which creates directories from it).
//!
//! Only the directories on the current path are open, and each holds just its own
//! direct names, so memory is bounded by the listings of those directories — the same
//! order as one `read_dir` per level, never the whole archive.

use corfs_core::{NAME_END, key_name, name_spelling};
use std::cmp::Ordering;

/// Key names (what follows the kind byte, see `corfs_core::key_name`) packed into one
/// buffer: a directory can hold millions of files.
#[derive(Default)]
pub(crate) struct Names {
    buf: Vec<u8>,
    ends: Vec<usize>,
}

impl Names {
    fn push(&mut self, name: &[u8]) {
        self.buf.extend_from_slice(name);
        self.ends.push(self.buf.len());
    }

    fn get(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |j| self.ends[j]);
        &self.buf[start..self.ends[i]]
    }

    /// The name whose searchable part (see [`stem`]) is `q`. Binary search: names are
    /// pushed in key order (on unsorted, corrupt input the answer may be wrong, but
    /// never a panic).
    pub(crate) fn find(&self, q: &[u8]) -> Option<&[u8]> {
        let (mut lo, mut hi) = (0, self.ends.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match stem(self.get(mid)).cmp(q) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(self.get(mid)),
            }
        }
        None
    }
}

/// The part of a key name that identifies it: up to and including `0xFE` in a
/// case-insensitive archive, the whole name otherwise. Key names sort by it.
pub(crate) fn stem(key_name: &[u8]) -> &[u8] {
    match key_name.iter().position(|&b| b == NAME_END) {
        Some(i) => &key_name[..=i],
        None => key_name,
    }
}

/// Order of directory subtrees in key order: by `name + "/"` (so `a.b` before `a`).
pub(crate) fn subtree_order(a: &[u8], b: &[u8]) -> Ordering {
    a.iter().chain(b"/").cmp(b.iter().chain(b"/"))
}

struct Dir {
    /// Length of the tracked paths while this directory is innermost.
    path_len: usize,
    files: Names,
    /// Key names of child directories that had entries beneath them, in subtree order.
    subdirs: Vec<Box<[u8]>>,
    /// Child directory entries seen (`verify`/`extract` only).
    entries: Names,
}

impl Dir {
    fn new(path_len: usize) -> Dir {
        Dir {
            path_len,
            files: Names::default(),
            subdirs: Vec::new(),
            entries: Names::default(),
        }
    }
}

/// A directory left by the walk.
pub(crate) struct Closed {
    /// As searched (folded in a case-insensitive archive); `""` for the root.
    pub path: Vec<u8>,
    /// Key names of the child directories with entries beneath them, in key order:
    /// these must have directory entries, which sort after everything else here.
    pub subdirs: Vec<Box<[u8]>>,
    pub entries: Names,
}

/// A path that would be both a file and a directory (`spelling` false), or an open
/// directory spelled differently (`spelling` true): the new one and the existing one,
/// both as spelled.
pub(crate) struct Conflict {
    pub path: Vec<u8>,
    pub existing: Vec<u8>,
    pub spelling: bool,
}

pub(crate) struct DirTracker {
    /// Path of the innermost open directory as searched, and as spelled (the same
    /// length and `/` positions: folding keeps both).
    path: Vec<u8>,
    spelled: Vec<u8>,
    /// `open[0]` is the root.
    open: Vec<Dir>,
    /// Name new directories with case-insensitive key names (spec §6.4).
    case_insensitive: bool,
}

impl DirTracker {
    pub fn new(case_insensitive: bool) -> DirTracker {
        DirTracker {
            path: Vec::new(),
            spelled: Vec::new(),
            open: vec![Dir::new(0)],
            case_insensitive,
        }
    }

    /// Makes `dir` (a valid path as searched, or `""` for the root; `spelled` is the
    /// same path as spelled) the innermost open directory: directories not on its path
    /// are closed into `closed` (deepest first) and the missing ones opened. Returns how
    /// many were opened. On a conflict nothing changes.
    pub fn enter(
        &mut self,
        dir: &[u8],
        spelled: &[u8],
        closed: &mut Vec<Closed>,
    ) -> Result<usize, Conflict> {
        let mut keep = self.open.len();
        while keep > 1 && !within(dir, &self.path[..self.open[keep - 1].path_len]) {
            keep -= 1;
        }
        let base = self.open[keep - 1].path_len;
        // A directory has one spelling (spec §6.4): keys hold only folded parents, so a
        // second spelling of an open directory could not be told apart later.
        let have = &self.spelled[..base];
        if spelled.get(..base) != Some(have) {
            return Err(Conflict {
                path: spelled.get(..base).unwrap_or(spelled).to_vec(),
                existing: have.to_vec(),
                spelling: true,
            });
        }
        // Only the first directory to open can clash: the deeper ones are new and empty.
        if dir.len() > base {
            let from = if base == 0 { 0 } else { base + 1 };
            let end = component_end(dir, from);
            let q = self.query(&dir[from..end]);
            if let Some(f) = self.open[keep - 1].files.find(&q) {
                return Err(Conflict {
                    path: spelled.get(..end).unwrap_or(spelled).to_vec(),
                    existing: join(have, name_spelling(f)),
                    spelling: false,
                });
            }
        }
        while self.open.len() > keep {
            closed.push(self.close());
        }
        let mut opened = 0;
        while self.path.len() < dir.len() {
            let from = if self.path.is_empty() {
                0
            } else {
                self.path.len() + 1
            };
            let end = component_end(dir, from);
            let name: Box<[u8]> = if self.case_insensitive {
                key_name(spelled.get(from..end).unwrap_or_default(), true).into()
            } else {
                dir[from..end].into()
            };
            if let Some(parent) = self.open.last_mut() {
                parent.subdirs.push(name);
            }
            self.path.clear();
            self.path.extend_from_slice(&dir[..end]);
            self.spelled.clear();
            self.spelled
                .extend_from_slice(spelled.get(..end).unwrap_or(&dir[..end]));
            self.open.push(Dir::new(end));
            opened += 1;
        }
        Ok(opened)
    }

    /// The searchable form of a directory name in this walk.
    fn query(&self, name: &[u8]) -> Vec<u8> {
        let mut q = name.to_vec();
        if self.case_insensitive {
            q.push(NAME_END);
        }
        q
    }

    /// Records a file (its key name) in the innermost directory.
    pub fn add_file(&mut self, key_name: &[u8]) {
        if let Some(d) = self.open.last_mut() {
            d.files.push(key_name);
        }
    }

    /// Records a directory entry (its key name) in the innermost directory.
    pub fn add_dir_entry(&mut self, key_name: &[u8]) -> Result<(), Conflict> {
        let Some(d) = self.open.last_mut() else {
            return Ok(());
        };
        if let Some(f) = d.files.find(stem(key_name)) {
            return Err(Conflict {
                path: join(&self.spelled, name_spelling(key_name)),
                existing: join(&self.spelled, name_spelling(f)),
                spelling: false,
            });
        }
        d.entries.push(key_name);
        Ok(())
    }

    /// Whether the innermost directory has opened a child `name` (had entries beneath
    /// it). Only for a case-sensitive walk, where key names are plain names.
    pub fn has_subdir(&self, name: &[u8]) -> bool {
        self.open.last().is_some_and(|d| {
            d.subdirs
                .binary_search_by(|s| subtree_order(s, name))
                .is_ok()
        })
    }

    /// Closes every directory, the root last.
    pub fn finish(&mut self, closed: &mut Vec<Closed>) {
        while !self.open.is_empty() {
            closed.push(self.close());
        }
    }

    fn close(&mut self) -> Closed {
        let mut d = self.open.pop().unwrap_or_else(|| Dir::new(0));
        d.subdirs.sort_unstable();
        let path = self.path.clone();
        let len = self.open.last().map_or(0, |p| p.path_len);
        self.path.truncate(len);
        self.spelled.truncate(len);
        Closed {
            path,
            subdirs: d.subdirs,
            entries: d.entries,
        }
    }
}

/// `dir` is `open` or below it (`open` = `""` is the root).
fn within(dir: &[u8], open: &[u8]) -> bool {
    open.is_empty()
        || dir
            .strip_prefix(open)
            .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

fn component_end(path: &[u8], from: usize) -> usize {
    path[from..]
        .iter()
        .position(|&b| b == b'/')
        .map_or(path.len(), |i| from + i)
}

/// `dir/name`, or `name` at the root.
pub(crate) fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
    if !dir.is_empty() {
        p.extend_from_slice(dir);
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

/// Splits a path into (parent directory, name); the parent of a top-level path is `""`.
pub(crate) fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[Box<[u8]>]) -> Vec<String> {
        v.iter()
            .map(|n| String::from_utf8(n.to_vec()).unwrap())
            .collect()
    }

    #[test]
    fn closes_deepest_first_and_sorts_by_name() {
        let mut t = DirTracker::new(false);
        let mut closed = Vec::new();
        assert_eq!(t.enter(b"", b"", &mut closed).ok(), Some(0));
        t.add_file(b"top");
        // Subtree order: "a.b/" < "a/" but the names come back sorted by name.
        assert_eq!(t.enter(b"a.b", b"a.b", &mut closed).ok(), Some(1));
        assert_eq!(t.enter(b"a/x/y", b"a/x/y", &mut closed).ok(), Some(3));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].path, b"a.b");
        closed.clear();
        // `a` is not a child of the innermost directory `a/x/y`.
        assert!(!t.has_subdir(b"a"));
        assert_eq!(t.enter(b"b", b"b", &mut closed).ok(), Some(1));
        let paths: Vec<&[u8]> = closed.iter().map(|c| c.path.as_slice()).collect();
        assert_eq!(paths, [&b"a/x/y"[..], b"a/x", b"a"]);
        closed.clear();
        t.finish(&mut closed);
        assert_eq!(closed.last().unwrap().path, b"");
        assert_eq!(names(&closed.last().unwrap().subdirs), ["a", "a.b", "b"]);
    }

    #[test]
    fn conflicts_leave_state_unchanged() {
        let mut t = DirTracker::new(false);
        let mut closed = Vec::new();
        t.enter(b"d", b"d", &mut closed).ok().unwrap();
        t.add_file(b"f");
        t.add_file(b"g");
        assert!(
            matches!(t.enter(b"d/g/x", b"d/g/x", &mut closed), Err(c) if c.path == b"d/g" && c.existing == b"d/g")
        );
        assert!(closed.is_empty());
        assert!(matches!(t.add_dir_entry(b"f"), Err(c) if c.path == b"d/f"));
        assert!(t.add_dir_entry(b"e").is_ok());
        assert_eq!(t.enter(b"d/h", b"d/h", &mut closed).ok(), Some(1));
        t.enter(b"d", b"d", &mut closed).ok().unwrap();
        assert!(t.has_subdir(b"h") && !t.has_subdir(b"e"));
    }

    #[test]
    fn case_insensitive_names_and_conflicts() {
        let mut t = DirTracker::new(true);
        let mut closed = Vec::new();
        t.enter(b"", b"", &mut closed).ok().unwrap();
        // Key order: "ab" before "a" (0xFE sorts after letters).
        for n in ["AB", "a", "Readme"] {
            t.add_file(&key_name(n.as_bytes(), true));
        }
        let c = t.enter(b"readme", b"README", &mut closed).err().unwrap();
        assert_eq!(
            (c.path, c.existing),
            (b"README".to_vec(), b"Readme".to_vec())
        );
        let c = t.add_dir_entry(&key_name(b"Ab", true)).err().unwrap();
        assert_eq!((c.path, c.existing), (b"Ab".to_vec(), b"AB".to_vec()));
        assert_eq!(t.enter(b"map/x", b"Map/X", &mut closed).ok(), Some(2));
        // The same directories spelled differently: rejected, nothing changes.
        let c = t.enter(b"map/x/y", b"map/X/y", &mut closed).err().unwrap();
        assert!(c.spelling && c.path == b"map/X" && c.existing == b"Map/X");
        assert_eq!(t.enter(b"map/x/y", b"Map/X/y", &mut closed).ok(), Some(1));
        t.finish(&mut closed);
        let root = closed.last().unwrap();
        assert_eq!(&*root.subdirs[0], b"map\xfeMap");
    }

    #[test]
    fn names_contains() {
        let mut n = Names::default();
        for x in ["", "a", "ab", "b", "日本"] {
            n.push(x.as_bytes());
        }
        for x in ["", "a", "ab", "b", "日本"] {
            assert!(n.find(x.as_bytes()).is_some(), "{x}");
        }
        for x in ["0", "aa", "c", "日"] {
            assert!(n.find(x.as_bytes()).is_none(), "{x}");
        }
    }
}
