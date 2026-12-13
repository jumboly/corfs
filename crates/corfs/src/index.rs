//! Path lookups and directory listings, shared by the local and the remote reader.
//! This is the only place where a caller's path becomes an entry key.

use crate::Result;
use crate::tree::{join, split_parent};
use corfs_core::{
    Extent, Header, Kind, NAME_END, PrefixScan, Table, find_block, find_in_block, fold_ascii,
    listing_prefix, name_spelling, query_key, validate_name, validate_path,
};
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

fn ci(ix: &impl Index) -> bool {
    ix.header().case_insensitive
}

/// The entry `path` of `kind`, in any ASCII case in a case-insensitive archive:
/// one root search and at most one block (spec §5, §6.4). Returns its extent and,
/// when `spelling` is wanted, its name as spelled in the archive.
fn find(
    ix: &impl Index,
    kind: Kind,
    path: &str,
    spelling: bool,
) -> Result<Option<(Extent, Vec<u8>)>> {
    let ci = ci(ix);
    let q = query_key(kind, path.as_bytes(), ci);
    let root = ix.root()?;
    let Some(b) = find_block(&root, &q, ci)? else {
        return Ok(None);
    };
    let bytes = ix.block(b)?;
    let block = Table::parse(bytes.as_ref())?;
    let Some((i, e)) = find_in_block(&block, &q, ci)? else {
        return Ok(None);
    };
    let mut name = Vec::new();
    if spelling {
        if let Some((key, _)) = block.cursor(i)?.next()? {
            let prefix_len = q.len() - usize::from(ci) - path_name_len(path);
            name = name_spelling(key.get(prefix_len..).unwrap_or_default()).to_vec();
        }
    }
    Ok(Some((e, name)))
}

/// Length of the last component of `path` (folding keeps lengths).
fn path_name_len(path: &str) -> usize {
    path.rsplit('/').next().map_or(0, str::len)
}

/// The extent of file `path`.
pub(crate) fn file(ix: &impl Index, path: &str) -> Result<Option<Extent>> {
    Ok(find(ix, Kind::File, path, false)?.map(|(e, _)| e))
}

/// How directory `dir` (a path as searched) is spelled in the archive; `None` if it
/// has no entry.
pub(crate) fn dir_spelling(ix: &impl Index, dir: &str) -> Result<Option<Vec<u8>>> {
    Ok(find(ix, Kind::Dir, dir, true)?.map(|(_, n)| n))
}

/// `""` is the root directory, which always exists.
pub(crate) fn stat(ix: &impl Index, path: &str) -> Result<Option<Stat>> {
    if path.is_empty() {
        return Ok(Some(Stat::Dir));
    }
    // File key first: stat-then-open of a file is the hot path, and the block that
    // answers the stat is the one the open needs, so a cold file still costs one block
    // fetch in total. A directory costs at most two (its file key misses in one block,
    // its directory key sits after its whole subtree, usually in another).
    if let Some((e, _)) = find(ix, Kind::File, path, false)? {
        return Ok(Some(Stat::File(e)));
    }
    Ok(find(ix, Kind::Dir, path, false)?.map(|_| Stat::Dir))
}

/// The stored path of the entry at `path`: the file key first, then the directory
/// key, as `stat`. In a case-insensitive archive keys hold only folded parents
/// (spec §6.4), so each ancestor's spelling costs a lookup of its own.
pub(crate) fn stored_path(ix: &impl Index, path: &str) -> Result<Option<String>> {
    if path.is_empty() {
        return Ok(Some(String::new()));
    }
    let ci = ci(ix);
    let name = match find(ix, Kind::File, path, ci)? {
        Some((_, name)) => name,
        None => match find(ix, Kind::Dir, path, ci)? {
            Some((_, name)) => name,
            None => return Ok(None),
        },
    };
    if !ci {
        // Found by exact match, so this is the stored path.
        return Ok(Some(path.to_owned()));
    }
    let mut folded = path.as_bytes().to_vec();
    fold_ascii(&mut folded);
    let (parent, own) = split_parent(&folded);
    let (mut dir, mut spelled) = (Vec::new(), Vec::new());
    enter_spelled(ix, parent, &mut dir, &mut spelled)?;
    // As `enter_spelled`: a spelling that does not fit (a corrupt archive) is not used.
    let name = if name.len() == own.len() { &name } else { own };
    Ok(Some(String::from_utf8(join(&spelled, name)).map_err(
        |_| corfs_core::Error::Corrupt("path is not UTF-8"),
    )?))
}

/// Moves `dir`/`spelled` to the directory `to` (as searched), looking up the spelling of
/// each directory not already on the path. A directory without an entry (a corrupt
/// archive; `verify` reports it) keeps its folded name.
pub(crate) fn enter_spelled(
    ix: &impl Index,
    to: &[u8],
    dir: &mut Vec<u8>,
    spelled: &mut Vec<u8>,
) -> Result<()> {
    if dir.as_slice() == to {
        return Ok(());
    }
    let keep = common_dirs(dir, to);
    dir.truncate(keep);
    spelled.truncate(keep);
    for name in to[keep..].split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        if !dir.is_empty() {
            dir.push(b'/');
            spelled.push(b'/');
        }
        dir.extend_from_slice(name);
        let path = std::str::from_utf8(dir)
            .map_err(|_| corfs_core::Error::Corrupt("path is not UTF-8"))?;
        match dir_spelling(ix, path)? {
            Some(s) if s.len() == name.len() => spelled.extend_from_slice(&s),
            _ => spelled.extend_from_slice(name),
        }
    }
    Ok(())
}

/// Length of the longest common ancestor-or-self of two directory paths.
fn common_dirs(a: &[u8], b: &[u8]) -> usize {
    let n = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let at_boundary = |p: &[u8]| p.len() == n || p.get(n) == Some(&b'/');
    if at_boundary(a) && at_boundary(b) {
        return n;
    }
    a[..n].iter().rposition(|&c| c == b'/').unwrap_or(0)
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
/// (by name; in a case-insensitive archive by folded name, where a name sorts after
/// longer names it begins, e.g. `ab` before `a`). Names are as spelled in the archive.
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
    let root = ix.root()?;
    for kind in [Kind::File, Kind::Dir] {
        if kinds.is_some_and(|k| k != kind) {
            continue;
        }
        let prefix = listing_prefix(kind, dir.as_bytes(), ci);
        let resume = match after {
            // Resuming after a directory: every file has been listed already.
            Some((_, Kind::Dir)) if kind == Kind::File => continue,
            // The smallest key after every key of `name`.
            Some((name, k)) if k == kind => {
                let mut r = [&prefix[..], name.as_bytes()].concat();
                if ci {
                    fold_ascii(&mut r[prefix.len()..]);
                    r.extend_from_slice(&[NAME_END, 0xFF]);
                } else {
                    r.push(0);
                }
                Some(r)
            }
            _ => None,
        };
        let mut scan = PrefixScan::new(&root, &prefix, resume.as_deref())?;
        while let Some(b) = scan.next_block() {
            let block = ix.block(b)?;
            let flow = scan.feed(&Table::parse(block.as_ref())?, |rest, e| {
                let name = match child_name(name_spelling(rest)) {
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

/// The name to resume after must not be empty (spec §6.5): `""` would be before every
/// name in a case-sensitive archive and after every name in a case-insensitive one
/// (`fold(c) FE` vs `FE`). Any other string is a position, a name or not (a seek by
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
