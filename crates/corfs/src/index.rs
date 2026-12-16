//! Path lookups and directory listings, shared by the local and the remote reader.
//! This is the only place where a caller's path becomes an entry key.

use crate::Result;
use corfs_core::{
    Extent, Header, Kind, PrefixScan, Table, entry_key, fold_ascii, listing_prefix, validate_name,
    validate_path,
};
use std::borrow::Cow;
use std::convert::Infallible;
use std::ops::ControlFlow;

/// What a path is: a file with its extent (offset, length, CRC-32C), or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stat {
    File(Extent),
    Dir,
}

impl Stat {
    pub fn kind(&self) -> Kind {
        match self {
            Stat::File(_) => Kind::File,
            Stat::Dir => Kind::Dir,
        }
    }

    /// The file's length; 0 for a directory.
    // No `is_empty`: a `Stat` is not a collection, and for a directory "empty" would
    // read as "has no children", which this does not know.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        match self {
            Stat::File(e) => e.length,
            Stat::Dir => 0,
        }
    }
}

/// One child of a directory, as listed by `read_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub stat: Stat,
}

/// What a reader provides: the header, the root table and index block `i`.
pub(crate) trait Index {
    type Block<'a>: AsRef<[u8]>
    where
        Self: 'a;
    fn header(&self) -> &Header;
    fn root(&self) -> Result<Table<'_>>;
    fn block(&self, i: usize) -> Result<Self::Block<'_>>;
}

/// `path` as stored: folded in a case-insensitive archive (spec §6.4), whose keys hold
/// folded paths only, so that any spelling finds the entry by an exact search.
pub(crate) fn searched(case_insensitive: bool, path: &str) -> Cow<'_, str> {
    if case_insensitive && path.bytes().any(|b| b.is_ascii_uppercase()) {
        let mut p = path.as_bytes().to_vec();
        fold_ascii(&mut p);
        // Folding changes ASCII bytes only, so the result is still UTF-8.
        Cow::Owned(String::from_utf8(p).unwrap_or_default())
    } else {
        Cow::Borrowed(path)
    }
}

fn ci(ix: &impl Index) -> bool {
    ix.header().case_insensitive
}

/// The entry `path` (as stored) of `kind`: one root search and at most one block
/// (spec §5).
fn find(ix: &impl Index, kind: Kind, path: &str) -> Result<Option<Extent>> {
    let key = entry_key(kind, path.as_bytes());
    let root = ix.root()?;
    let Some(b) = root.floor(&key)? else {
        return Ok(None);
    };
    let bytes = ix.block(b)?;
    Ok(Table::parse(bytes.as_ref())?.get(&key)?)
}

/// The extent of file `path`.
pub(crate) fn file(ix: &impl Index, path: &str) -> Result<Option<Extent>> {
    find(ix, Kind::File, &searched(ci(ix), path))
}

/// `""` is the root directory, which always exists.
pub(crate) fn stat(ix: &impl Index, path: &str) -> Result<Option<Stat>> {
    if path.is_empty() {
        return Ok(Some(Stat::Dir));
    }
    let path = searched(ci(ix), path);
    // File key first: stat-then-open of a file is the hot path, and the block that
    // answers the stat is the one the open needs, so a cold file still costs one block
    // fetch in total. A directory costs at most two (its file key misses in one block,
    // its directory key sits after its whole subtree, usually in another).
    if let Some(e) = find(ix, Kind::File, &path)? {
        return Ok(Some(Stat::File(e)));
    }
    Ok(find(ix, Kind::Dir, &path)?.map(|_| Stat::Dir))
}

/// The stored path of the entry at `path`, as `stat` finds it: `path` itself, folded
/// in a case-insensitive archive (which keeps no other spelling, spec §6.4).
pub(crate) fn stored_path(ix: &impl Index, path: &str) -> Result<Option<String>> {
    let path = searched(ci(ix), path);
    Ok(stat(ix, &path)?.map(|_| path.into_owned()))
}

/// Bytes of the root table plus every index block, from the extents in the root alone.
pub(crate) fn index_bytes(ix: &impl Index) -> u64 {
    let Ok(root) = ix.root() else {
        return 0;
    };
    // Saturating: only a corrupt root can make the sum overflow, and this is a size
    // for display, not an offset anything is read at.
    (0..root.len())
        .filter_map(|i| root.extent(i).ok())
        .fold(ix.header().root.length, |n, e| n.saturating_add(e.length))
}

/// Children of `dir`: its files, then its subdirectories, each group in key order
/// (by name as stored). In a case-insensitive archive `dir` and the name of `after`
/// are folded first, and the names listed are the stored, folded ones.
/// Only `kinds` (both if `None`) are listed; a kind not asked for is not read. Continues
/// after `after` if given, which keeps its meaning in the combined order: after a
/// directory no file follows, after a file every directory does. `f` returning `Break`
/// stops the listing.
pub(crate) fn list<B>(
    ix: &impl Index,
    dir: &str,
    kinds: Option<Kind>,
    after: Option<(&str, Kind)>,
    mut f: impl FnMut(&str, Stat) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    if !dir.is_empty() {
        validate_path(dir.as_bytes())?;
    }
    check_after(after)?;
    let ci = ci(ix);
    let dir = searched(ci, dir);
    let root = ix.root()?;
    for kind in [Kind::File, Kind::Dir] {
        if kinds.is_some_and(|k| k != kind) {
            continue;
        }
        let prefix = listing_prefix(kind, dir.as_bytes());
        let resume = match after {
            // Resuming after a directory: every file has been listed already.
            Some((_, Kind::Dir)) if kind == Kind::File => continue,
            // The smallest key after the key of `name`.
            Some((name, k)) if k == kind => {
                let mut r = [&prefix[..], searched(ci, name).as_bytes()].concat();
                r.push(0);
                Some(r)
            }
            _ => None,
        };
        let mut scan = PrefixScan::new(&root, &prefix, resume.as_deref())?;
        while let Some(b) = scan.next_block() {
            let block = ix.block(b)?;
            let flow = scan.feed(&Table::parse(block.as_ref())?, |rest, e| {
                let name = match child_name(rest) {
                    Ok(n) => n,
                    Err(e) => return ControlFlow::Break(Err(e)),
                };
                let stat = match kind {
                    Kind::File => Stat::File(e),
                    Kind::Dir => Stat::Dir,
                };
                f(name, stat).map_break(Ok)
            })?;
            match flow {
                ControlFlow::Break(Ok(b)) => return Ok(ControlFlow::Break(b)),
                ControlFlow::Break(Err(e)) => return Err(e),
                ControlFlow::Continue(()) => {}
            }
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// The name to resume after must not be empty (spec §6.5): no listing yields `""`, so
/// it can only be a mistake. Any other string is a position, a name or not (a seek by
/// prefix resumes after strings that are not names).
pub(crate) fn check_after(after: Option<(&str, Kind)>) -> Result<()> {
    if after.is_some_and(|(name, _)| name.is_empty()) {
        return Err(corfs_core::Error::InvalidPath("empty name to resume after").into());
    }
    Ok(())
}

pub(crate) fn read_dir(ix: &impl Index, dir: &str) -> Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    list(ix, dir, None, None, |name, stat| {
        out.push(DirEntry {
            name: name.to_owned(),
            stat,
        });
        ControlFlow::<Infallible>::Continue(())
    })?;
    Ok(out)
}

/// A listed name must be one path component; a corrupt index must not hand out `a/b`.
fn child_name(name: &[u8]) -> Result<&str> {
    validate_name(name)
        .map_err(|_| corfs_core::Error::Corrupt("invalid name in directory listing").into())
}
