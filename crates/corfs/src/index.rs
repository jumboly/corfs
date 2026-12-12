//! Path lookups and directory listings, shared by the local and the remote reader.
//! This is the only place where a caller's path becomes an entry key.

use crate::Result;
use corfs_core::{
    Extent, Header, Kind, NAME_END, PrefixScan, Table, find_block, find_in_block, fold_ascii,
    listing_prefix, name_spelling, query_key, validate_path,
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

/// Children of `dir`: its files, then its subdirectories, each group in key order
/// (by name; in a case-insensitive archive by folded name, where a name sorts after
/// longer names it begins, e.g. `ab` before `a`). Names are as spelled in the archive.
/// Continues after `after` if given (its `len` is ignored). `f` returning `Break`
/// stops the listing.
pub(crate) fn for_each_dir_entry<B>(
    ix: &impl Index,
    dir: &str,
    after: Option<(&str, Metadata)>,
    mut f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    if !dir.is_empty() {
        validate_path(dir.as_bytes())?;
    }
    let ci = ci(ix);
    let root = ix.root()?;
    for kind in [Kind::File, Kind::Dir] {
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
    let bad = corfs_core::Error::Corrupt("invalid name in directory listing");
    if name.contains(&b'/') || validate_path(name).is_err() {
        return Err(bad.into());
    }
    std::str::from_utf8(name).map_err(|_| bad.into())
}
