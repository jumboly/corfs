//! Packing a tree of files: the walk that feeds [`ArchiveWriter`] in its order, over the
//! file system ([`pack_dir`]) or any other tree ([`PackSource`]).

use crate::progress::{CHUNK, Progress, Reporter, cancelled_io, is_cancelled_io};
use crate::tree::subtree_order;
use crate::writer::{ArchiveWriter, Stats, WriteOptions};
use crate::{Error, Result, io_at};
use corfs_core::{HEADER_LEN, fold_ascii, key_name, validate_name};
use std::fs;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// A tree of files and directories for [`pack_source`] to pack: the file system
/// ([`DirSource`]) or anything else that can list a directory and read a file (the
/// CLI expands ZIP and CORFS containers this way, and [`merge`](crate::merge) joins
/// archives).
///
/// A source only says what one directory holds. The walk owns everything else (the
/// writer's order, rejecting two children that become the same path, ASCII case
/// folding, progress), so that every tree is packed by the same rules and the same
/// tree gives the same bytes whatever it is read from.
pub trait PackSource {
    /// A file or directory of the tree, as the source finds it again.
    type Node;

    /// The directory to pack.
    fn root(&self) -> Self::Node;

    /// Appends the children of directory `dir` to `out`, in any order. Each name must
    /// be one path component (spec §6.1); a name the walk rejects, or two children that
    /// would be the same path in the archive, fail the packing.
    ///
    /// The walk lists every directory twice, once to count the tree (which sizes the
    /// root reservation and the progress total) and once to pack it, and expects the
    /// same answer both times.
    fn list(&mut self, dir: &Self::Node, out: &mut Vec<PackEntry<Self::Node>>) -> Result<()>;

    /// Calls `f` with the contents of file `file` and returns what it returns. Errors
    /// of the source's own reads should name the file; they come back through `f`.
    fn read(
        &mut self,
        file: &Self::Node,
        f: &mut dyn FnMut(&mut dyn Read) -> Result<()>,
    ) -> Result<()>;

    /// Where `node` comes from, for error messages, when its archive path alone does
    /// not say it (an entry of an expanded ZIP, say). `None` by default.
    fn origin(&self, node: &Self::Node) -> Option<String> {
        let _ = node;
        None
    }
}

/// One child of a directory, as listed by [`PackSource::list`].
#[derive(Debug, Clone)]
pub struct PackEntry<N> {
    /// The name in the archive (one path component).
    pub name: String,
    pub is_dir: bool,
    pub node: N,
}

/// The file system below a directory, as [`pack_dir`] packs it: regular files and
/// directories. Symlinks, special files and non-UTF-8 names are errors rather than
/// silent omissions. Nodes are file system paths.
#[derive(Debug, Clone)]
pub struct DirSource {
    root: PathBuf,
}

impl DirSource {
    /// The tree below `src`, to be packed into a new archive at `dst`. Fails when `dst`
    /// would be inside `src`: the temporary file is created next to `dst`, so the walk
    /// would read the archive into itself.
    pub fn new(src: &Path, dst: &Path) -> Result<DirSource> {
        let dst_dir = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let dst_real = fs::canonicalize(dst_dir).map_err(|e| io_at(dst_dir, e))?;
        if dst_real.starts_with(fs::canonicalize(src).map_err(|e| io_at(src, e))?) {
            return Err(Error::InvalidInput(format!(
                "{}: the archive must not be created inside the source directory",
                dst.display()
            )));
        }
        Ok(DirSource {
            root: src.to_path_buf(),
        })
    }
}

impl PackSource for DirSource {
    type Node = PathBuf;

    fn root(&self) -> PathBuf {
        self.root.clone()
    }

    fn list(&mut self, dir: &PathBuf, out: &mut Vec<PackEntry<PathBuf>>) -> Result<()> {
        for e in fs::read_dir(dir).map_err(|e| io_at(dir, e))? {
            let e = e.map_err(|e| io_at(dir, e))?;
            let name = e.file_name().into_string().map_err(|n| {
                Error::InvalidInput(format!("{}: file name is not UTF-8", dir.join(n).display()))
            })?;
            // `file_type` does not follow symlinks, so a link is reported as one.
            let ft = e.file_type().map_err(|err| io_at(&e.path(), err))?;
            if !ft.is_dir() && !ft.is_file() {
                return Err(Error::InvalidInput(format!(
                    "{}: not a regular file or directory (symlinks and special files are not supported)",
                    e.path().display()
                )));
            }
            out.push(PackEntry {
                name,
                is_dir: ft.is_dir(),
                node: e.path(),
            });
        }
        Ok(())
    }

    fn read(
        &mut self,
        file: &PathBuf,
        f: &mut dyn FnMut(&mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        let mut r = fs::File::open(file).map_err(|e| io_at(file, e))?;
        f(&mut r).map_err(|e| match e {
            // Rewrapping would lose the cancellation the error carries.
            Error::Io(io) if !is_cancelled_io(&io) => io_at(file, io),
            other => other,
        })
    }
}

/// Packs every regular file and directory under `src` into a new archive at `dst`.
///
/// Walks depth first: in each directory its files (by name), then its subdirectories
/// (by name + `/`), which is the writer's order without a global sort and holds one
/// directory listing per depth level. Every directory is declared, so empty ones are
/// kept. Symlinks, special files and non-UTF-8 names are errors rather than silent
/// omissions, as are two names that become the same path under `case_insensitive`.
///
/// `opts.root_reserve` is replaced by an estimate from a count of the tree (an extra
/// pass over the directory listings only), so that the root usually lands at the front.
pub fn pack_dir(src: &Path, dst: &Path, opts: WriteOptions) -> Result<Stats> {
    pack_dir_with_progress(src, dst, opts, |_| ControlFlow::Continue(()))
}

/// [`pack_dir`] with progress reports and cancellation (see [`Progress`] for when
/// `progress` is called; `bytes` counts bytes read from source files, `total_files` is
/// the number of files found by the counting pass, and paths are archive paths).
///
/// Cancelling fails with an error for which [`Error::is_cancelled`] is true, as any
/// other failure does: nothing appears at `dst`, and the temporary files are removed.
pub fn pack_dir_with_progress(
    src: &Path,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> Result<Stats> {
    pack_source(&mut DirSource::new(src, dst)?, dst, opts, progress)
}

/// Packs the tree of `source` into a new archive at `dst`, as [`pack_dir_with_progress`]
/// packs a directory (which is this function over a [`DirSource`]): the same walk, the
/// same counting pass for `opts.root_reserve` and the progress total, the same errors
/// for names that collide. A tree that lists the same names and contents as a
/// directory gives the same bytes as packing that directory.
pub fn pack_source<S: PackSource>(
    source: &mut S,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> Result<Stats> {
    pack_checked(source, dst, opts, progress, |_| Ok(()))
}

/// [`pack_source`], with `check` given the number of files the counting pass found
/// before anything is written.
pub(crate) fn pack_checked<S: PackSource>(
    source: &mut S,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
    check: impl FnOnce(u64) -> Result<()>,
) -> Result<Stats> {
    let root = source.root();
    let (entries, dirs) = count_entries(source, &root)?;
    check(entries - dirs)?;
    let opts = WriteOptions {
        root_reserve: root_reserve(entries, opts.block_size),
        ..opts
    };
    let mut rep = Reporter::new(progress, Some(entries - dirs));
    let mut w = ArchiveWriter::create(dst, opts)?;
    let mut prefix = String::new();
    walk(&mut w, source, &root, &mut prefix, &mut rep)?;
    w.finish()
}

/// A source file read for packing, counted into the progress, with a report after
/// each further `CHUNK` bytes. A cancellation surfaces as the read's error, which fails
/// the `add` like any read error would.
struct Counted<'r, F> {
    file: &'r mut dyn Read,
    rep: &'r mut Reporter<F>,
    path: &'r str,
    since: usize,
}

impl<F: FnMut(&Progress<'_>) -> ControlFlow<()>> Read for Counted<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.rep.add_bytes(n);
        self.since += n;
        if self.since >= CHUNK {
            self.since = 0;
            self.rep.report(self.path).map_err(|_| cancelled_io())?;
        }
        Ok(n)
    }
}

/// Files and directories below `dir` (each is one index entry), and how many of them
/// are directories, from the listings alone, without opening files (for the file system;
/// an expanding source opens its containers), so that sizing the reservation costs
/// little next to packing. Names are not checked: the real walk rejects them. A tree
/// that changes in between only makes the estimate (and the progress total) off.
fn count_entries<S: PackSource>(source: &mut S, dir: &S::Node) -> Result<(u64, u64)> {
    let mut list = Vec::new();
    source.list(dir, &mut list)?;
    let (mut n, mut dirs) = (list.len() as u64, 0);
    for e in list {
        if e.is_dir {
            let (a, b) = count_entries(source, &e.node)?;
            n += a;
            dirs += 1 + b;
        }
    }
    Ok((n, dirs))
}

/// Encoded bytes per index entry: 20 (extent) + 2 (varints) + 0.25 (restart slot) +
/// unshared key bytes. Measured on synthetic tile paths: 10M files took 4,357 blocks of
/// 64 KiB, i.e. 28.5 bytes per entry.
const EST_ENTRY_BYTES: u64 = 29;
/// Root bytes per index block: 20 (extent) + 2 (varints) + 0.25 (restart slot) + the
/// unshared part of the block's first key. Measured on the same paths: 148 KB for 4,357
/// blocks and 1.44 MB for 43,677 blocks, i.e. 33-34 bytes per block.
const EST_ROOT_ENTRY_BYTES: u64 = 34;
/// Covers a one-block root (34 bytes + its first key) with keys up to ~220 bytes, so
/// small archives get a front root too, while costing a tiny archive only this much.
const MIN_ROOT_RESERVE: u64 = 256;
/// A remote reader opens with one request for the first 64 KiB. A root that does not
/// fit there costs a second request wherever it is, so reserving more would only
/// leave unused zeros (megabytes at 100M files, and unbounded for tiny block sizes).
const MAX_ROOT_RESERVE: u64 = (64 << 10) - HEADER_LEN as u64;

/// Bytes to reserve for the root of an archive with `entries` index entries.
///
/// The root has one entry per index block (8-byte table header + one root entry per
/// block), and blocks ≈ entries × bytes per entry / `block_size` (never more blocks than
/// entries: a block holds at least one). The per-entry and per-block sizes depend on
/// path lengths, which are unknown here, so the estimate is doubled; a root that still
/// does not fit merely goes at the end. The result is capped at what a one-request
/// open can use, so an archive never carries more than 64 KiB of reservation.
fn root_reserve(entries: u64, block_size: usize) -> u64 {
    // No entries: the root is 8 bytes right after the header anyway.
    if entries == 0 {
        return 0;
    }
    let bs = (block_size as u64).max(1);
    let blocks = entries
        .saturating_mul(EST_ENTRY_BYTES)
        .div_ceil(bs)
        .min(entries);
    let root = blocks
        .saturating_mul(EST_ROOT_ENTRY_BYTES)
        .saturating_add(8);
    root.saturating_mul(2)
        .clamp(MIN_ROOT_RESERVE, MAX_ROOT_RESERVE)
}

/// A listed child with its name as searched: folded in a case-insensitive archive.
struct Named<N> {
    searched: Vec<u8>,
    entry: PackEntry<N>,
}

fn walk<S: PackSource, F: FnMut(&Progress<'_>) -> ControlFlow<()>>(
    w: &mut ArchiveWriter,
    source: &mut S,
    dir: &S::Node,
    prefix: &mut String,
    rep: &mut Reporter<F>,
) -> Result<()> {
    let ci = w.case_insensitive();
    let mut list = Vec::new();
    source.list(dir, &mut list)?;
    let mut named = Vec::with_capacity(list.len());
    for entry in list {
        // A name with '/' would put the entry into another directory, out of the
        // order this walk relies on, so it is rejected here rather than by the writer.
        if let Err(c) = validate_name(entry.name.as_bytes()) {
            return Err(Error::InvalidInput(format!(
                "{}: {c}",
                describe(source, prefix, &entry)
            )));
        }
        let mut searched = entry.name.clone().into_bytes();
        if ci {
            fold_ascii(&mut searched);
        }
        named.push(Named { searched, entry });
    }
    if let Some((a, b)) = collision(&mut named) {
        let how = if a.entry.name == b.entry.name {
            "the same path"
        } else {
            "the same path ignoring case"
        };
        return Err(Error::InvalidInput(format!(
            "{} and {}: {how}",
            describe(source, prefix, &a.entry),
            describe(source, prefix, &b.entry)
        )));
    }
    let (mut dirs, mut files): (Vec<_>, Vec<_>) = named.into_iter().partition(|n| n.entry.is_dir);
    // The writer's order (spec §6.2, §6.4): files by key name, which in a
    // case-insensitive archive is not plain name order (`ab` before `a`), then
    // subtrees by searched name + '/'.
    files.sort_by_cached_key(|n| key_name(n.entry.name.as_bytes(), ci));
    dirs.sort_unstable_by(|a, b| subtree_order(&a.searched, &b.searched));
    for n in files {
        let len = prefix.len();
        prefix.push_str(&n.entry.name);
        let path = prefix.as_str();
        source.read(&n.entry.node, &mut |file| {
            let mut f = Counted {
                file,
                rep: &mut *rep,
                path,
                since: 0,
            };
            w.add(path, &mut f)
        })?;
        rep.file(prefix)?;
        prefix.truncate(len);
    }
    for n in dirs {
        let len = prefix.len();
        prefix.push_str(&n.entry.name);
        w.add_dir(prefix)?;
        rep.report(prefix)?;
        prefix.push('/');
        walk(w, source, &n.entry.node, prefix, rep)?;
        prefix.truncate(len);
    }
    Ok(())
}

/// The archive path of a listed child, with where it comes from when the source says.
fn describe<S: PackSource>(source: &S, prefix: &str, e: &PackEntry<S::Node>) -> String {
    match source.origin(&e.node) {
        Some(o) => format!("{prefix}{} ({o})", e.name),
        None => format!("{prefix}{}", e.name),
    }
}

/// Two children (files or directories alike) that are searched as the same name: the
/// same name twice, or, folded, names equal ignoring case. Sorts `named` to find them,
/// so that which pair is reported does not depend on the listing order.
fn collision<N>(named: &mut [Named<N>]) -> Option<(&Named<N>, &Named<N>)> {
    named.sort_unstable_by(|a, b| (&a.searched, &a.entry.name).cmp(&(&b.searched, &b.entry.name)));
    named
        .windows(2)
        .position(|p| p[0].searched == p[1].searched)
        .map(|i| (&named[i], &named[i + 1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_name_both_originals() {
        let named = |v: &[(&str, bool)]| -> Vec<Named<()>> {
            v.iter()
                .map(|&(n, is_dir)| {
                    let mut searched = n.as_bytes().to_vec();
                    fold_ascii(&mut searched);
                    Named {
                        searched,
                        entry: PackEntry {
                            name: n.to_string(),
                            is_dir,
                            node: (),
                        },
                    }
                })
                .collect()
        };
        let pair = |v: &mut Vec<Named<()>>| {
            collision(v).map(|(a, b)| (a.entry.name.clone(), b.entry.name.clone()))
        };
        let s = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        let mut v = named(&[
            ("a", false),
            ("README", false),
            ("b", false),
            ("Readme", false),
        ]);
        assert_eq!(pair(&mut v), s("README", "Readme"));
        let mut v = named(&[("Readme", false), ("README", true)]);
        assert_eq!(pair(&mut v), s("README", "Readme"));
        let mut v = named(&[("Docs", true), ("x", false), ("DOCS", true)]);
        assert_eq!(pair(&mut v), s("DOCS", "Docs"));
        // The same name twice (a source other than the file system can list that).
        let mut v = named(&[("roads", true), ("x", false), ("roads", false)]);
        assert_eq!(pair(&mut v), s("roads", "roads"));
        // Non-ASCII letters are not folded, so these stay distinct.
        let mut v = named(&[
            ("É", false),
            ("é", false),
            ("Ａ", false),
            ("ａ", false),
            ("a", false),
        ]);
        assert_eq!(pair(&mut v), None);
    }

    #[test]
    fn root_reserve_estimate() {
        let k = 64 << 10;
        assert_eq!(root_reserve(0, k), 0);
        assert_eq!(root_reserve(1, k), MIN_ROOT_RESERVE);
        assert_eq!(root_reserve(1_000, k), MIN_ROOT_RESERVE);
        // 443 blocks: 2 × (8 + 443 × 34).
        assert_eq!(root_reserve(1_000_000, k), 30_140);
        // Beyond what a one-request open can use, the reservation stops growing.
        assert_eq!(root_reserve(100_000_000, k), MAX_ROOT_RESERVE);
        assert_eq!(root_reserve(u64::MAX, 1), MAX_ROOT_RESERVE);
        // One entry per block at most, and no overflow.
        assert_eq!(root_reserve(100, 1), 2 * (8 + 100 * 34));
        assert_eq!(root_reserve(100, 0), 2 * (8 + 100 * 34));
    }
}
