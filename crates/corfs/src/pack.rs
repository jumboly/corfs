//! Packing a tree of files: the walk that feeds [`ArchiveWriter`] in its order, over the
//! file system ([`pack_dir`]) or any other tree ([`PackSource`]).

use crate::progress::{CHUNK, Progress, Reporter, cancelled_io, is_cancelled_io};
use crate::tree::subtree_order;
use crate::writer::{ArchiveWriter, Stats, WriteOptions};
use crate::{Error, Result, io_at};
use corfs_core::{HEADER_LEN, fold_ascii, validate_name};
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
    /// The walk lists every directory once, and reads the files of a directory before
    /// it lists the next one.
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
/// `opts.root_reserve` is replaced, so that the root usually lands at the front: by an
/// estimate from the number of entries when the tree's paths and contents (with a few
/// bytes per entry) come to at most 16 MiB, which is held in memory until the walk
/// ends; by the largest reservation a one-request open can use (64 KiB with the header)
/// otherwise. The tree is walked once; there is no counting pass.
pub fn pack_dir(src: &Path, dst: &Path, opts: WriteOptions) -> Result<Stats> {
    pack_dir_with_progress(src, dst, opts, |_| ControlFlow::Continue(()))
}

/// [`pack_dir`] with progress reports and cancellation (see [`Progress`] for when
/// `progress` is called; `bytes` counts bytes read from source files, `total_files` is
/// `None` since the tree is not counted ahead, and paths are archive paths).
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
/// same `opts.root_reserve`, no progress total, the same errors for names that
/// collide. A tree that lists the same names and contents as a
/// directory gives the same bytes as packing that directory.
pub fn pack_source<S: PackSource>(
    source: &mut S,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> Result<Stats> {
    pack_checked(source, dst, opts, progress, None, |_| Ok(()))
}

/// [`pack_source`], with `total_files` for the progress and `check` given the number of
/// files the walk found, after the walk and before the archive is finished.
pub(crate) fn pack_checked<S: PackSource>(
    source: &mut S,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
    total_files: Option<u64>,
    check: impl FnOnce(u64) -> Result<()>,
) -> Result<Stats> {
    pack_held(source, dst, opts, progress, total_files, check, HOLD_LIMIT)
}

/// [`pack_checked`] holding back at most `limit` bytes (a parameter so that tests can
/// cross it with small trees).
fn pack_held<S: PackSource>(
    source: &mut S,
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
    total_files: Option<u64>,
    check: impl FnOnce(u64) -> Result<()>,
    limit: u64,
) -> Result<Stats> {
    let mut out = Out {
        dst,
        opts,
        limit,
        w: None,
        held: Held::default(),
        files: 0,
        dirs: 0,
    };
    let mut rep = Reporter::new(progress, total_files);
    let root = source.root();
    walk(&mut out, source, &root, &mut String::new(), &mut rep)?;
    check(out.files)?;
    let w = match out.w {
        Some(w) => w,
        // The whole tree was held, so its size is known and sizes the reservation.
        None => create(
            dst,
            opts,
            root_reserve(out.files + out.dirs, opts.block_size),
            &out.held,
        )?,
    };
    w.finish()
}

/// Bytes held in memory before the writer is created (see [`Held::bytes`]). A tree that
/// fits is packed with a reservation sized from its exact entry count, as a count of
/// the tree would size it. A larger one gets [`MAX_ROOT_RESERVE`] without knowing its
/// count: at most 64 KiB of zeros in an archive of more than 16 MiB, and the estimate
/// would only reach that size anyway from some two million entries (64 KiB blocks).
/// Paths and the per-entry table count as well as contents, so that millions of empty
/// files still reach it and the memory stays bounded by it.
const HOLD_LIMIT: u64 = 16 << 20;

/// Entries walked but not yet written, in the writer's order.
#[derive(Default)]
struct Held {
    paths: String,
    data: Vec<u8>,
    /// For each entry, where its path ends in `paths` and, for a file, where its
    /// contents end in `data` (`None` for a directory). One allocation per buffer
    /// rather than per entry keeps the overhead of many small entries down.
    ends: Vec<(usize, Option<usize>)>,
}

/// What one entry costs in [`Held::ends`]: its size on a 64-bit target. Fixed rather
/// than `size_of`, because where holding stops decides the root reservation and so the
/// output's bytes, which must be the same for the same tree on every target.
const ENTRY_BYTES: usize = 24;

impl Held {
    /// Paths, contents and the table of entries: what the limit bounds.
    fn bytes(&self) -> u64 {
        (self.paths.len() + self.data.len() + self.ends.len() * ENTRY_BYTES) as u64
    }
}

/// The walk's output: entries held in memory until the tree turns out larger than
/// `limit`, then an [`ArchiveWriter`]. Holding back is what lets a single walk (every
/// directory listed once, files read as soon as they are found) still size the root
/// reservation of a small archive from its entry count.
struct Out<'a> {
    dst: &'a Path,
    opts: WriteOptions,
    limit: u64,
    w: Option<ArchiveWriter>,
    held: Held,
    files: u64,
    dirs: u64,
}

impl Out<'_> {
    fn add_dir(&mut self, path: &str) -> Result<()> {
        self.dirs += 1;
        if let Some(w) = &mut self.w {
            return w.add_dir(path);
        }
        self.held.paths.push_str(path);
        self.held.ends.push((self.held.paths.len(), None));
        self.start_if_over()
    }

    fn add(&mut self, path: &str, r: &mut dyn Read) -> Result<()> {
        self.files += 1;
        if let Some(w) = &mut self.w {
            return w.add(path, r);
        }
        let room = self
            .limit
            .saturating_sub(self.held.bytes() + (path.len() + ENTRY_BYTES) as u64);
        let start = self.held.data.len();
        // One byte past the room tells a file that does not fit without reading it
        // all: a multi-gigabyte file is never held whole.
        Read::take(&mut *r, room.saturating_add(1)).read_to_end(&mut self.held.data)?;
        if (self.held.data.len() - start) as u64 > room {
            let mut w = create(self.dst, self.opts, MAX_ROOT_RESERVE, &self.held)?;
            let head = self.held.data.get(start..).unwrap_or_default();
            w.add(path, &mut head.chain(r))?;
            self.held = Held::default();
            self.w = Some(w);
            return Ok(());
        }
        self.held.paths.push_str(path);
        self.held
            .ends
            .push((self.held.paths.len(), Some(self.held.data.len())));
        self.start_if_over()
    }

    /// Past the limit without contents (paths and entries, or a long last path), writing
    /// starts.
    fn start_if_over(&mut self) -> Result<()> {
        if self.held.bytes() > self.limit {
            self.w = Some(create(self.dst, self.opts, MAX_ROOT_RESERVE, &self.held)?);
            self.held = Held::default();
        }
        Ok(())
    }
}

/// A writer for `dst` with `root_reserve`, given the held entries.
fn create(dst: &Path, opts: WriteOptions, root_reserve: u64, held: &Held) -> Result<ArchiveWriter> {
    let mut w = ArchiveWriter::create(
        dst,
        WriteOptions {
            root_reserve,
            ..opts
        },
    )?;
    let (mut path_at, mut data_at) = (0, 0);
    for &(path_end, data_end) in &held.ends {
        let path = held.paths.get(path_at..path_end).unwrap_or_default();
        path_at = path_end;
        match data_end {
            None => w.add_dir(path)?,
            Some(end) => {
                w.add(path, &mut held.data.get(data_at..end).unwrap_or_default())?;
                data_at = end;
            }
        }
    }
    Ok(w)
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
        // Never past the next report: a caller with a large buffer (`read_to_end` grows
        // its own) would otherwise get several MiB per call and a report only after each.
        let len = buf.len().min(CHUNK - self.since);
        let n = self.file.read(&mut buf[..len])?;
        self.rep.add_bytes(n);
        self.since += n;
        if self.since >= CHUNK {
            self.since = 0;
            self.rep.report(self.path).map_err(|_| cancelled_io())?;
        }
        Ok(n)
    }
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
    w: &mut Out<'_>,
    source: &mut S,
    dir: &S::Node,
    prefix: &mut String,
    rep: &mut Reporter<F>,
) -> Result<()> {
    let ci = w.opts.case_insensitive;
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
    // The writer's order (spec §6.2): files by name as stored (folded in a
    // case-insensitive archive, spec §6.4), then subtrees by that name + '/'. The
    // writer folds the paths itself; this only puts them in its order.
    files.sort_unstable_by(|a, b| a.searched.cmp(&b.searched));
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
    use crate::{Archive, Stat};
    use std::collections::BTreeMap;

    /// An in-memory tree (`None` for a directory) that counts how it is walked.
    #[derive(Default)]
    struct Mem {
        tree: BTreeMap<String, Option<Vec<u8>>>,
        lists: BTreeMap<String, u32>,
        /// Directories listed when the first file was read.
        listed_at_first_read: Option<usize>,
    }

    impl Mem {
        fn new(entries: &[(&str, Option<&[u8]>)]) -> Mem {
            Mem {
                tree: entries
                    .iter()
                    .map(|(p, d)| (p.to_string(), d.map(<[u8]>::to_vec)))
                    .collect(),
                ..Mem::default()
            }
        }

        /// What the walk holds of the whole tree, as `Held::bytes` counts it.
        fn held_bytes(&self) -> u64 {
            self.tree
                .iter()
                .map(|(p, d)| (p.len() + d.as_ref().map_or(0, Vec::len) + ENTRY_BYTES) as u64)
                .sum()
        }
    }

    impl PackSource for Mem {
        type Node = String;
        fn root(&self) -> String {
            String::new()
        }
        fn list(&mut self, dir: &String, out: &mut Vec<PackEntry<String>>) -> Result<()> {
            *self.lists.entry(dir.clone()).or_default() += 1;
            let prefix = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            for (p, d) in &self.tree {
                if let Some(name) = p.strip_prefix(&prefix).filter(|n| !n.contains('/')) {
                    out.push(PackEntry {
                        name: name.to_string(),
                        is_dir: d.is_none(),
                        node: p.clone(),
                    });
                }
            }
            Ok(())
        }
        fn read(
            &mut self,
            file: &String,
            f: &mut dyn FnMut(&mut dyn Read) -> Result<()>,
        ) -> Result<()> {
            self.listed_at_first_read.get_or_insert(self.lists.len());
            let data = self.tree.get(file).cloned().flatten().unwrap_or_default();
            f(&mut &data[..])
        }
    }

    fn pack(src: &mut Mem, dst: &Path, limit: u64) -> Archive {
        let opts = WriteOptions::default();
        let none = |_: &Progress<'_>| ControlFlow::Continue(());
        pack_held(src, dst, opts, none, None, |_| Ok(()), limit).unwrap();
        let a = Archive::open_mapped(dst).unwrap();
        a.verify().unwrap();
        for (p, d) in &src.tree {
            match d {
                Some(d) => assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]), "{p}"),
                None => assert_eq!(a.stat(p).unwrap(), Some(Stat::Dir), "{p}"),
            }
        }
        a
    }

    /// Where file data starts: the lowest offset of a non-empty file.
    fn data_start(a: &Archive, src: &Mem) -> u64 {
        src.tree
            .iter()
            .filter(|(_, d)| d.as_ref().is_some_and(|d| !d.is_empty()))
            .map(|(p, _)| match a.stat(p).unwrap() {
                Some(Stat::File(e)) => e.offset,
                other => panic!("{p}: {other:?}"),
            })
            .min()
            .unwrap()
    }

    fn tiles() -> Mem {
        let mut t = Vec::new();
        for z in 0..3 {
            t.push((format!("{z}"), None));
            for x in 0..4 {
                t.push((format!("{z}/{x}"), None));
                for y in 0..4 {
                    t.push((format!("{z}/{x}/{y}.png"), Some(vec![z as u8; 10 + y])));
                }
            }
        }
        t.push(("empty".into(), None));
        let t: Vec<(&str, Option<&[u8]>)> =
            t.iter().map(|(p, d)| (p.as_str(), d.as_deref())).collect();
        Mem::new(&t)
    }

    #[test]
    fn lists_each_directory_once_and_reads_files_as_found() {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = tiles();
        let none = |_: &Progress<'_>| ControlFlow::Continue(());
        let opts = WriteOptions::default();
        pack_source(&mut src, &tmp.path().join("t.corfs"), opts, none).unwrap();
        let dirs = 1 + src.tree.values().filter(|d| d.is_none()).count();
        assert_eq!(src.lists.len(), dirs);
        assert!(src.lists.values().all(|&n| n == 1), "{:?}", src.lists);
        // Depth first: the root, `0` and `0/0`, not the whole tree.
        assert_eq!(src.listed_at_first_read, Some(3));
    }

    #[test]
    fn held_tree_gets_the_estimated_reservation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = tiles();
        let entries = src.tree.len() as u64;
        let bytes = src.held_bytes();
        // Exactly at the limit is still held.
        let a = pack(&mut src, &tmp.path().join("t.corfs"), bytes);
        let reserve = root_reserve(entries, WriteOptions::default().block_size);
        assert_eq!(data_start(&a, &src), HEADER_LEN as u64 + reserve);
        assert_eq!(a.header().unwrap().root.offset, HEADER_LEN as u64);
    }

    #[test]
    fn larger_tree_gets_the_largest_reservation() {
        let front = HEADER_LEN as u64 + MAX_ROOT_RESERVE;
        let tmp = tempfile::tempdir().unwrap();
        // One byte over: the last file crosses the limit.
        let mut src = tiles();
        let bytes = src.held_bytes();
        let a = pack(&mut src, &tmp.path().join("a.corfs"), bytes - 1);
        assert_eq!(data_start(&a, &src), front);
        assert_eq!(a.header().unwrap().root.offset, HEADER_LEN as u64);
        // A file far larger than the limit, read past it once writing has started.
        let big: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        for limit in [0, 1, 20, 1_000] {
            let mut src = Mem::new(&[("a", Some(b"abc")), ("b/big", Some(&big)), ("b", None)]);
            let a = pack(&mut src, &tmp.path().join(format!("b{limit}.corfs")), limit);
            assert_eq!(data_start(&a, &src), front, "limit {limit}");
        }
        // Empty files: the limit is reached without contents, by paths and entries.
        let names: Vec<String> = (0..100).map(|i| format!("d/{i:03}")).collect();
        let mut t: Vec<(&str, Option<&[u8]>)> =
            names.iter().map(|n| (n.as_str(), Some(&b""[..]))).collect();
        t.extend([("d", None), ("z", Some(&b"x"[..]))]);
        let mut src = Mem::new(&t);
        let a = pack(&mut src, &tmp.path().join("c.corfs"), 200);
        assert_eq!(data_start(&a, &src), front);
    }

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
