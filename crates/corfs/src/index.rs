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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata {
    File { len: u64 },
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: Metadata,
}

/// Which children a directory listing yields. A directory's files and its
/// subdirectories are two separate ranges of the index (spec §6.2), so asking for one
/// kind reads only that range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKinds {
    Files,
    Dirs,
    /// Files, then subdirectories.
    All,
}

impl ListKinds {
    fn wants(self, kind: Kind) -> bool {
        match self {
            ListKinds::Files => kind == Kind::File,
            ListKinds::Dirs => kind == Kind::Dir,
            ListKinds::All => true,
        }
    }
}

/// An entry found by `lookup`, with its path as stored in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    File { path: String, extent: Extent },
    Dir { path: String },
}

impl Found {
    /// The path as stored in the archive (`""` for the root directory).
    pub fn path(&self) -> &str {
        match self {
            Found::File { path, .. } | Found::Dir { path } => path,
        }
    }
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
pub(crate) fn metadata(ix: &impl Index, path: &str) -> Result<Option<Metadata>> {
    if path.is_empty() {
        return Ok(Some(Metadata::Dir));
    }
    // File key first: stat-then-open of a file is the hot path, and the block that
    // answers the stat is the one the open needs, so a cold file still costs one block
    // fetch in total. A directory costs at most two (its file key misses in one block,
    // its directory key sits after its whole subtree, usually in another).
    if let Some((e, _)) = find(ix, Kind::File, path, false)? {
        return Ok(Some(Metadata::File { len: e.length }));
    }
    Ok(find(ix, Kind::Dir, path, false)?.map(|_| Metadata::Dir))
}

/// The entry at `path` with its stored path: the file key first, then the directory
/// key, as `metadata`. In a case-insensitive archive keys hold only folded parents
/// (spec §6.4), so each ancestor's spelling costs a lookup of its own.
pub(crate) fn lookup(ix: &impl Index, path: &str) -> Result<Option<Found>> {
    if path.is_empty() {
        return Ok(Some(Found::Dir {
            path: String::new(),
        }));
    }
    let ci = ci(ix);
    let (extent, name) = match find(ix, Kind::File, path, ci)? {
        Some((e, name)) => (Some(e), name),
        None => match find(ix, Kind::Dir, path, ci)? {
            Some((_, name)) => (None, name),
            None => return Ok(None),
        },
    };
    let path = if ci {
        let mut folded = path.as_bytes().to_vec();
        fold_ascii(&mut folded);
        let (parent, own) = split_parent(&folded);
        let (mut dir, mut spelled) = (Vec::new(), Vec::new());
        enter_spelled(ix, parent, &mut dir, &mut spelled)?;
        // As `enter_spelled`: a spelling that does not fit (a corrupt archive) is not used.
        let name = if name.len() == own.len() { &name } else { own };
        String::from_utf8(join(&spelled, name))
            .map_err(|_| corfs_core::Error::Corrupt("path is not UTF-8"))?
    } else {
        // Found by exact match, so this is the stored path.
        path.to_owned()
    };
    Ok(Some(match extent {
        Some(extent) => Found::File { path, extent },
        None => Found::Dir { path },
    }))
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
/// Continues after `after` if given (its `len` is ignored). `f` returning `Break`
/// stops the listing.
pub(crate) fn for_each_dir_entry<B>(
    ix: &impl Index,
    dir: &str,
    after: Option<(&str, Metadata)>,
    f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    for_each_dir_entry_by_kind(ix, dir, ListKinds::All, after, f)
}

/// [`for_each_dir_entry`] restricted to `kinds`; a kind not asked for is not read.
/// `after` keeps its meaning in the combined order: after a directory no file follows,
/// after a file every directory does.
pub(crate) fn for_each_dir_entry_by_kind<B>(
    ix: &impl Index,
    dir: &str,
    kinds: ListKinds,
    after: Option<(&str, Metadata)>,
    mut f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    if !dir.is_empty() {
        validate_path(dir.as_bytes())?;
    }
    let ci = ci(ix);
    let root = ix.root()?;
    for kind in [Kind::File, Kind::Dir] {
        if !kinds.wants(kind) {
            continue;
        }
        let prefix = listing_prefix(kind, dir.as_bytes(), ci);
        let resume = match after {
            // Resuming after a directory: every file has been listed already.
            Some((_, Metadata::Dir)) if kind == Kind::File => continue,
            // The smallest key after every key of `name`.
            Some((name, m)) if (m == Metadata::Dir) == (kind == Kind::Dir) => {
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
                let m = match kind {
                    Kind::File => Metadata::File { len: e.length },
                    Kind::Dir => Metadata::Dir,
                };
                f(name, m).map_break(Ok)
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

pub(crate) fn read_dir(ix: &impl Index, dir: &str) -> Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    for_each_dir_entry(ix, dir, None, |name, kind| {
        out.push(DirEntry {
            name: name.to_owned(),
            kind,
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
