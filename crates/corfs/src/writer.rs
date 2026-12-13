use crate::progress::{CHUNK, Progress, Reporter, cancelled_io, is_cancelled_io};
use crate::tree::{Closed, DirTracker, split_parent, subtree_order};
use crate::{Error, Result, io_at};
use corfs_core::{
    Extent, HEADER_LEN, Header, Kind, MAX_BLOCK_LEN, MAX_KEY_LEN, TableBuilder, crc32c,
    crc32c_append, entry_key_into, fold_ascii, key_name, listing_prefix, validate_path,
};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

const BUF_LEN: usize = 256 << 10;
/// Largest growth of a table by one entry: extent + restart slot + two 2-byte varints + key.
const MAX_ENTRY_LEN: usize = 20 + 4 + 4 + MAX_KEY_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dedup {
    None,
    /// Only among consecutive files with the same parent directory.
    Directory,
    /// Across the whole archive.
    Archive,
}

#[derive(Debug, Clone, Copy)]
pub struct WriteOptions {
    pub dedup: Dedup,
    /// Target encoded size of an index block in bytes.
    pub block_size: usize,
    /// Make paths look up ignoring ASCII case while keeping their spelling (spec §6.4;
    /// `A`-`Z` only, nothing Unicode). Two paths equal ignoring case cannot coexist.
    pub case_insensitive: bool,
    /// Bytes reserved right after the header for the root table (spec §2). If the root
    /// fits when the archive is finished it is written there, so a remote reader gets
    /// header and root with one request for the start of the object; otherwise it goes
    /// at the end and the reservation stays unreferenced zeros. File data starts at
    /// `64 + root_reserve`. [`pack_dir`] sets this itself from a count of the source tree.
    pub root_reserve: u64,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            dedup: Dedup::None,
            block_size: 64 << 10,
            case_insensitive: false,
            // No reservation: a raw writer's output stays as before unless asked.
            root_reserve: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub files: u64,
    /// Directory entries (every non-root directory).
    pub dirs: u64,
    /// File data actually stored (after dedup).
    pub data_bytes: u64,
    pub deduped_files: u64,
    pub deduped_bytes: u64,
    /// Index blocks plus the root table.
    pub index_bytes: u64,
    pub archive_bytes: u64,
}

/// The name of a file in the destination directory, deleted on drop.
struct Temp {
    path: PathBuf,
}

impl Temp {
    fn create(dir: &Path, stem: &str) -> io::Result<(Temp, fs::File)> {
        let pid = std::process::id();
        // A counter rather than randomness keeps the crate dependency-free; `create_new`
        // turns a clash with a leftover file into trying the next name, not a hazard.
        for i in 0..1000 {
            let path = dir.join(format!(".{stem}.{pid}.{i}.corfs-tmp"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(f) => return Ok((Temp { path }, f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{}: too many leftover temporary files", dir.display()),
        ))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Builds an archive from files (and, for empty directories, directories) supplied in
/// key order.
///
/// **Call order:** every call has an order key, and the keys must strictly increase
/// bytewise: for [`add`](Self::add) it is the file's entry key (parent `/` + `0x00` +
/// name), for [`add_dir`](Self::add_dir) it is the path + `/`. In other words, add a
/// directory's files first (by name), then its subdirectories one whole subtree at a
/// time (ordered by name + `/`, so `a.b` comes before `a`). A depth-first walk that does
/// this is what [`pack_dir`] does. With [`WriteOptions::case_insensitive`] the keys
/// are those of spec §6.4: files go by `fold(name) + 0xFE [+ name]`, so a name comes
/// after longer names it begins (`ab` before `a`), and directories by `fold(path) + "/"`.
///
/// Directory entries are derived: every ancestor of an added path gets one, emitted
/// when the walk leaves its parent (they sort after the parent's subtrees), so
/// `add_dir` is only needed for empty directories. Memory beyond the dedup table is
/// the direct names of the directories on the current path, i.e. one listing per level.
///
/// In that mode two paths equal ignoring case are rejected (file/file, dir/dir,
/// file/dir), and so is a second spelling of an open directory (`Map/a` then `map/b`);
/// the errors name both spellings. So is a path whose key would exceed 4096 bytes.
///
/// Nothing appears at `dst` until [`finish`](Self::finish) succeeds; dropping the
/// writer (or any error) removes the temporary files.
pub struct ArchiveWriter {
    dst: PathBuf,
    opts: WriteOptions,
    // Fields drop in declaration order: the handles must close before the `Temp`s
    // delete their names, because Windows cannot delete an open file.
    out: BufWriter<fs::File>,
    idx: BufWriter<fs::File>,
    out_tmp: Temp,
    /// Held only so that the index spool is deleted on drop.
    _idx_tmp: Temp,
    idx_len: u64,
    /// Where the next file's data starts.
    pos: u64,
    block: TableBuilder,
    /// One `(first key, offset within the index spool, length, crc)` per closed block.
    roots: Vec<(Vec<u8>, u64, u64, u32)>,
    /// Order key of the last call, and its path as given (for messages).
    last: Vec<u8>,
    /// A buffer for the next file's key.
    spare_key: Vec<u8>,
    last_path: String,
    tree: DirTracker,
    closed: Vec<Closed>,
    dedup: HashMap<(u64, [u8; 16]), Extent>,
    /// Parent directory of the last path, for `Dedup::Directory`.
    parent: Vec<u8>,
    buf: Vec<u8>,
    /// Set after an I/O error left the output inconsistent.
    poisoned: bool,
    stats: Stats,
    #[cfg(test)]
    force_hash: bool,
}

impl ArchiveWriter {
    pub fn create(dst: &Path, opts: WriteOptions) -> Result<Self> {
        // Written as a subtraction so a huge `block_size` cannot overflow.
        if opts.block_size > MAX_BLOCK_LEN as usize - MAX_ENTRY_LEN {
            return Err(Error::InvalidInput(format!(
                "block size must be at most {} bytes",
                MAX_BLOCK_LEN as usize - MAX_ENTRY_LEN
            )));
        }
        // Early, friendly check only; `finish` publishes without clobbering regardless.
        if dst.symlink_metadata().is_ok() {
            return Err(exists(dst));
        }
        let dir = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let stem = dst
            .file_name()
            .ok_or_else(|| Error::InvalidInput(format!("{}: not a file path", dst.display())))?
            .to_string_lossy()
            .into_owned();
        let (out_tmp, out) = Temp::create(dir, &stem)?;
        let (idx_tmp, idx) = match Temp::create(dir, &format!("{stem}.index")) {
            Ok(t) => t,
            Err(e) => {
                // Close before deleting (Windows cannot delete an open file).
                drop(out);
                drop(out_tmp);
                return Err(e.into());
            }
        };
        let data_start = (HEADER_LEN as u64)
            .checked_add(opts.root_reserve)
            .ok_or_else(|| Error::InvalidInput("root reservation too large".into()))?;
        let mut out = BufWriter::with_capacity(BUF_LEN, out);
        // Zeros until `finish`: an interrupted build never carries a valid header. The
        // reservation is written as zeros too, so that unused bytes are deterministic.
        io::copy(&mut io::repeat(0).take(data_start), &mut out)?;
        let idx = BufWriter::with_capacity(BUF_LEN, idx);
        Ok(ArchiveWriter {
            dst: dst.to_path_buf(),
            opts,
            out,
            idx,
            out_tmp,
            _idx_tmp: idx_tmp,
            idx_len: 0,
            pos: data_start,
            block: TableBuilder::new(),
            roots: Vec::new(),
            last: Vec::new(),
            spare_key: Vec::new(),
            last_path: String::new(),
            tree: DirTracker::new(opts.case_insensitive),
            closed: Vec::new(),
            dedup: HashMap::new(),
            parent: Vec::new(),
            buf: vec![0; BUF_LEN],
            poisoned: false,
            stats: Stats::default(),
            #[cfg(test)]
            force_hash: false,
        })
    }

    /// Adds one file (see the type's documentation for the required order).
    /// A rejected path leaves the writer usable; an I/O error does not.
    pub fn add(&mut self, path: &str, data: &mut dyn Read) -> Result<()> {
        self.check_usable()?;
        self.check_path(path)?;
        let ci = self.opts.case_insensitive;
        // The buffer of the key before last (see `done`): adding a file allocates nothing.
        let mut key = std::mem::take(&mut self.spare_key);
        entry_key_into(Kind::File, path.as_bytes(), ci, &mut key);
        let (parent, name) = split_parent(path.as_bytes());
        // Key = parent as searched + '/' + kind byte + key name (no '/' at the root);
        // the id (key up to 0xFE) is the same for every spelling of the path.
        let name_at = if parent.is_empty() {
            1
        } else {
            parent.len() + 2
        };
        let id_len = name_at + name.len() + usize::from(ci);
        self.check_order(path, &key, &key[..id_len])?;
        self.enter(path, &key[..parent.len()], parent)?;
        self.poisoned = true;
        self.emit_closed()?;
        let extent = self.write_data(&key[..parent.len()], data)?;
        self.tree.add_file(&key[name_at..]);
        self.push(&key, extent)?;
        self.stats.files += 1;
        self.done(key, path);
        Ok(())
    }

    /// Declares a directory, which makes an empty one part of the archive. Redundant
    /// (but allowed) for a directory that gets entries: its order key `path + "/"`
    /// (folded in a case-insensitive archive) puts the call before its contents.
    pub fn add_dir(&mut self, path: &str) -> Result<()> {
        self.check_usable()?;
        self.check_path(path)?;
        let mut key = path.as_bytes().to_vec();
        if self.opts.case_insensitive {
            fold_ascii(&mut key);
        }
        key.push(b'/');
        self.check_order(path, &key, &key)?;
        self.enter(path, &key[..path.len()], path.as_bytes())?;
        self.poisoned = true;
        self.emit_closed()?;
        self.done(key, path);
        Ok(())
    }

    fn check_usable(&self) -> Result<()> {
        if self.poisoned {
            return Err(Error::InvalidInput(
                "writer failed earlier; start over".into(),
            ));
        }
        Ok(())
    }

    /// Checks that `path` and the keys of it and its ancestors are valid.
    fn check_path(&self, path: &str) -> Result<()> {
        validate_path(path.as_bytes())?;
        if self.opts.case_insensitive {
            // The spelling makes a key longer than its path (spec §6.4); check the keys
            // of the path and of each ancestor, which the writer will store too.
            let mut start = 0;
            for end in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
                let len = start + 1 + ci_key_name_len(&path.as_bytes()[start..end]);
                if len > MAX_KEY_LEN {
                    return Err(Error::InvalidInput(format!(
                        "{}: too long for a case-insensitive archive (its key would be {len} \
                         bytes, over {MAX_KEY_LEN}, because a mixed-case name is stored twice)",
                        &path[..end]
                    )));
                }
                start = end + 1;
            }
        }
        Ok(())
    }

    /// `key` must follow the last call's order key; `id` is the part that names the
    /// path regardless of spelling, so equal ids are the same path twice.
    fn check_order(&self, path: &str, key: &[u8], id: &[u8]) -> Result<()> {
        let prev = &self.last_path;
        if !self.last.is_empty() && self.last.starts_with(id) {
            return Err(Error::InvalidInput(if self.opts.case_insensitive {
                format!("{path}: the same path as {prev} ignoring case")
            } else {
                format!("{path}: added twice")
            }));
        }
        if self.last.is_empty() || key > self.last.as_slice() {
            return Ok(());
        }
        Err(Error::InvalidInput(format!(
            "{path}: out of order (after {prev}); add a directory's files first, in key \
             order, then its subdirectories one whole subtree at a time, by name + '/' \
             (bytewise; add_dir(P) sorts as P + '/'; see ArchiveWriter)"
        )))
    }

    /// Moves the directory walk to `dir` (as searched; `spelled` as given), rejecting a
    /// path that would be both a file and a directory, or that spells an open
    /// directory differently, before anything changes.
    fn enter(&mut self, path: &str, dir: &[u8], spelled: &[u8]) -> Result<()> {
        let Err(c) = self.tree.enter(dir, spelled, &mut self.closed) else {
            return Ok(());
        };
        let (new, old) = (
            String::from_utf8_lossy(&c.path),
            String::from_utf8_lossy(&c.existing),
        );
        Err(Error::InvalidInput(if c.spelling {
            format!(
                "{path}: directory {new} was spelled {old} before; a case-insensitive \
                 archive keeps one spelling per directory"
            )
        } else if self.opts.case_insensitive {
            format!(
                "{path}: directory {new} and file {old} are the same path ignoring case; \
                 a path cannot be both a file and a directory"
            )
        } else {
            format!("{path}: {new} is already a file; a path cannot be both a file and a directory")
        }))
    }

    /// Writes the directory entries of the directories just left, in name order.
    fn emit_closed(&mut self) -> Result<()> {
        let mut closed = std::mem::take(&mut self.closed);
        for c in closed.drain(..) {
            let prefix = listing_prefix(Kind::Dir, &c.path, false);
            for name in &c.subdirs {
                self.push(&[&prefix[..], name].concat(), Extent::default())?;
                self.stats.dirs += 1;
            }
        }
        self.closed = closed;
        Ok(())
    }

    fn push(&mut self, key: &[u8], extent: Extent) -> Result<()> {
        self.block.push(key, extent)?;
        if self.block.encoded_len() >= self.opts.block_size {
            self.close_block()?;
        }
        Ok(())
    }

    fn done(&mut self, key: Vec<u8>, path: &str) {
        // The replaced key's buffer is reused by the next `add`.
        self.spare_key = std::mem::replace(&mut self.last, key);
        self.last_path.clear();
        self.last_path.push_str(path);
        self.poisoned = false;
    }

    /// `parent` is the file's parent directory as searched, for `Dedup::Directory`.
    fn write_data(&mut self, parent: &[u8], data: &mut dyn Read) -> Result<Extent> {
        let start = self.pos;
        let mut crc = 0;
        let mut hasher = (self.opts.dedup != Dedup::None).then(blake3::Hasher::new);
        loop {
            let n = match data.read(&mut self.buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            let chunk = &self.buf[..n];
            self.out.write_all(chunk)?;
            crc = crc32c_append(crc, chunk);
            if let Some(h) = &mut hasher {
                h.update(chunk);
            }
            self.pos += n as u64;
        }
        let extent = Extent {
            offset: start,
            length: self.pos - start,
            crc32c: crc,
        };
        let Some(hasher) = hasher else {
            return Ok(self.stored(extent));
        };
        if extent.length == 0 {
            return Ok(extent);
        }
        if self.opts.dedup == Dedup::Directory && parent != self.parent.as_slice() {
            self.dedup.clear();
            self.parent.clear();
            self.parent.extend_from_slice(parent);
        }
        let mut hash = [0u8; 16];
        hash.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
        #[cfg(test)]
        if self.force_hash {
            hash = [0; 16];
        }
        let slot = (extent.length, hash);
        let Some(&earlier) = self.dedup.get(&slot) else {
            self.dedup.insert(slot, extent);
            return Ok(self.stored(extent));
        };
        // A hash match is only a hint: aliasing different contents would silently
        // corrupt the archive, so compare the bytes themselves.
        self.out.flush()?;
        let f = self.out.get_mut();
        let same = same_bytes(f, earlier.offset, start, extent.length, &mut self.buf)?;
        f.seek(SeekFrom::Start(if same { start } else { self.pos }))?;
        if !same {
            return Ok(self.stored(extent));
        }
        self.pos = start;
        self.stats.deduped_files += 1;
        self.stats.deduped_bytes += extent.length;
        Ok(earlier)
    }

    fn stored(&mut self, e: Extent) -> Extent {
        self.stats.data_bytes += e.length;
        e
    }

    fn close_block(&mut self) -> Result<()> {
        let block = std::mem::take(&mut self.block);
        let Some(first) = block.first_key().map(<[u8]>::to_vec) else {
            return Ok(());
        };
        let bytes = block.finish();
        if bytes.len() as u64 > MAX_BLOCK_LEN {
            return Err(Error::InvalidInput("index block exceeds 16 MiB".into()));
        }
        self.idx.write_all(&bytes)?;
        let len = bytes.len() as u64;
        self.roots.push((first, self.idx_len, len, crc32c(&bytes)));
        self.idx_len += len;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Stats> {
        self.check_usable()?;
        self.tree.finish(&mut self.closed);
        self.emit_closed()?;
        self.close_block()?;
        let data_end = self.pos;
        // Index blocks were spooled because they can be far larger than memory.
        let mut idx = self.idx.into_inner().map_err(|e| e.into_error())?;
        idx.seek(SeekFrom::Start(0))?;
        let copied = io::copy(&mut idx, &mut self.out)?;
        if copied != self.idx_len {
            return Err(Error::Io(io::Error::other("index spool length changed")));
        }
        drop(idx);
        let mut root = TableBuilder::new();
        for (key, off, len, crc) in &self.roots {
            root.push(
                key,
                Extent {
                    offset: data_end + off,
                    length: *len,
                    crc32c: *crc,
                },
            )?;
        }
        let root = root.finish();
        // The root's length does not depend on where it goes (extents are fixed-size),
        // so the choice can be made now.
        let front = root.len() as u64 <= self.opts.root_reserve;
        let index_end = data_end + self.idx_len;
        let (root_offset, archive_length) = if front {
            // Written after the spool is closed: the buffered stream is past it.
            (HEADER_LEN as u64, index_end)
        } else {
            self.out.write_all(&root)?;
            (index_end, index_end + root.len() as u64)
        };
        let root_extent = Extent {
            offset: root_offset,
            length: root.len() as u64,
            crc32c: crc32c(&root),
        };
        let mut out = self.out.into_inner().map_err(|e| e.into_error())?;
        // A deduplicated file at the very end was written and then given back; drop its bytes.
        out.set_len(archive_length)?;
        if front {
            out.seek(SeekFrom::Start(root_offset))?;
            out.write_all(&root)?;
        }
        out.seek(SeekFrom::Start(0))?;
        out.write_all(
            &Header {
                archive_length,
                file_count: self.stats.files,
                root: root_extent,
                case_insensitive: self.opts.case_insensitive,
            }
            .encode(),
        )?;
        out.sync_all()?;
        drop(out);
        // A hard link is an atomic "create if absent" on Linux, macOS and Windows alike,
        // so a concurrently created `dst` is never clobbered; `rename` would replace it.
        // Filesystems without hard links (exFAT/FAT, some network mounts) are common for
        // moving datasets around, so there we fall back to check-then-rename and accept
        // its small race.
        match fs::hard_link(&self.out_tmp.path, &self.dst) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(exists(&self.dst)),
            Err(_) => {
                if self.dst.symlink_metadata().is_ok() {
                    return Err(exists(&self.dst));
                }
                fs::rename(&self.out_tmp.path, &self.dst).map_err(|e| io_at(&self.dst, e))?;
            }
        }
        // Make the new directory entry durable too (Unix only; Windows has no dir fsync).
        #[cfg(unix)]
        if let Some(dir) = self.dst.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::File::open(dir)?.sync_all()?;
        }
        self.stats.index_bytes = self.idx_len + root_extent.length;
        self.stats.archive_bytes = archive_length;
        // `out_tmp`/`idx_tmp` drop here and remove the temporary names.
        Ok(self.stats)
    }
}

fn exists(dst: &Path) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{}: already exists", dst.display()),
    ))
}

/// Length of `corfs_core::key_name` for a name (as spelled) in a case-insensitive archive.
fn ci_key_name_len(name: &[u8]) -> usize {
    if name.iter().any(u8::is_ascii_uppercase) {
        2 * name.len() + 1
    } else {
        name.len() + 1
    }
}

/// Compares two equal-length ranges of `f` (leaves the file position anywhere).
fn same_bytes(f: &mut fs::File, a: u64, b: u64, len: u64, buf: &mut [u8]) -> io::Result<bool> {
    let (x, y) = buf.split_at_mut(buf.len() / 2);
    let mut done = 0;
    while done < len {
        let n = (len - done).min(x.len() as u64) as usize;
        f.seek(SeekFrom::Start(a + done))?;
        f.read_exact(&mut x[..n])?;
        f.seek(SeekFrom::Start(b + done))?;
        f.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        done += n as u64;
    }
    Ok(true)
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
    // The temp file is created next to `dst`; inside `src` the walk would read the
    // archive into itself.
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
    let (entries, dirs) = count_entries(src)?;
    let opts = WriteOptions {
        root_reserve: root_reserve(entries, opts.block_size),
        ..opts
    };
    let mut rep = Reporter::new(progress, Some(entries - dirs));
    let mut w = ArchiveWriter::create(dst, opts)?;
    let mut prefix = String::new();
    walk(&mut w, src, &mut prefix, &mut rep)?;
    w.finish()
}

/// A source file read for packing, counted into the progress, with a report after
/// each further `CHUNK` bytes. A cancellation surfaces as the read's error, which fails
/// the `add` like any read error would.
struct Counted<'r, F> {
    file: fs::File,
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
/// are directories, counted from the listings alone, without `stat` or opening files, so
/// that sizing the reservation costs little next to packing. Names and entry types are
/// not checked: the real walk rejects them. A tree that changes in between only makes
/// the estimate (and the progress total) off.
fn count_entries(dir: &Path) -> Result<(u64, u64)> {
    let (mut n, mut dirs) = (0, 0);
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).map_err(|e| io_at(&d, e))? {
            let e = e.map_err(|e| io_at(&d, e))?;
            if e.file_type().map_err(|err| io_at(&e.path(), err))?.is_dir() {
                todo.push(e.path());
                dirs += 1;
            }
            n += 1;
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

fn walk<F: FnMut(&Progress<'_>) -> ControlFlow<()>>(
    w: &mut ArchiveWriter,
    dir: &Path,
    prefix: &mut String,
    rep: &mut Reporter<F>,
) -> Result<()> {
    // (name as searched: folded in a case-insensitive archive, name as found).
    let mut files: Vec<(Vec<u8>, String)> = Vec::new();
    let mut dirs: Vec<(Vec<u8>, String)> = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| io_at(dir, e))? {
        let e = e.map_err(|e| io_at(dir, e))?;
        let name = e.file_name().into_string().map_err(|n| {
            Error::InvalidInput(format!("{}: file name is not UTF-8", dir.join(n).display()))
        })?;
        // `file_type` does not follow symlinks, so a link is reported as one.
        let ft = e.file_type().map_err(|err| io_at(&e.path(), err))?;
        let mut stored = name.clone().into_bytes();
        if w.opts.case_insensitive {
            fold_ascii(&mut stored);
        }
        if ft.is_dir() {
            dirs.push((stored, name));
        } else if ft.is_file() {
            files.push((stored, name));
        } else {
            return Err(Error::InvalidInput(format!(
                "{}: not a regular file or directory (symlinks and special files are not supported)",
                e.path().display()
            )));
        }
    }
    if let Some((a, b)) = fold_collision(&files, &dirs) {
        return Err(Error::InvalidInput(format!(
            "{prefix}{a} and {prefix}{b}: the same path ignoring case"
        )));
    }
    // The writer's order (spec §6.2, §6.4): files by key name, which in a
    // case-insensitive archive is not plain name order (`ab` before `a`), then
    // subtrees by searched name + '/'.
    let ci = w.opts.case_insensitive;
    files.sort_by_cached_key(|(_, n)| key_name(n.as_bytes(), ci));
    dirs.sort_unstable_by(|a, b| subtree_order(&a.0, &b.0));
    for (_, name) in files {
        let path = dir.join(&name);
        let file = fs::File::open(&path).map_err(|e| io_at(&path, e))?;
        let len = prefix.len();
        prefix.push_str(&name);
        let mut f = Counted {
            file,
            rep,
            path: prefix,
            since: 0,
        };
        w.add(prefix, &mut f).map_err(|e| match e {
            // Rewrapping would lose the cancellation the error carries.
            Error::Io(io) if !is_cancelled_io(&io) => io_at(&path, io),
            other => other,
        })?;
        rep.file(prefix)?;
        prefix.truncate(len);
    }
    for (_, name) in dirs {
        let len = prefix.len();
        prefix.push_str(&name);
        w.add_dir(prefix)?;
        rep.report(prefix)?;
        prefix.push('/');
        walk(w, &dir.join(&name), prefix, rep)?;
        prefix.truncate(len);
    }
    Ok(())
}

/// Two names (files or directories alike) that are searched as the same name. Names
/// in one directory are distinct, so this can only come from folding.
fn fold_collision<'a>(
    files: &'a [(Vec<u8>, String)],
    dirs: &'a [(Vec<u8>, String)],
) -> Option<(&'a str, &'a str)> {
    let mut all: Vec<&(Vec<u8>, String)> = files.iter().chain(dirs).collect();
    all.sort_unstable();
    all.windows(2)
        .find(|p| p[0].0 == p[1].0)
        .map(|p| (p[0].1.as_str(), p[1].1.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Archive;

    #[test]
    fn hash_collision_does_not_alias() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("x.corfs");
        let opts = WriteOptions {
            dedup: Dedup::Archive,
            ..Default::default()
        };
        let mut w = ArchiveWriter::create(&dst, opts).unwrap();
        w.force_hash = true;
        w.add("a", &mut &b"same-len-1"[..]).unwrap();
        w.add("b", &mut &b"same-len-2"[..]).unwrap();
        w.add("c", &mut &b"same-len-1"[..]).unwrap();
        // With every hash forced equal, only the byte compare tells "a" and "b" apart.
        let stats = w.finish().unwrap();
        assert_eq!(stats.deduped_files, 1);
        assert_eq!(stats.data_bytes, 20);
        let a = Archive::open(&dst).unwrap();
        a.verify().unwrap();
        assert_eq!(a.get("a").unwrap().as_deref(), Some(&b"same-len-1"[..]));
        assert_eq!(a.get("b").unwrap().as_deref(), Some(&b"same-len-2"[..]));
        assert_eq!(a.get("c").unwrap().as_deref(), Some(&b"same-len-1"[..]));
    }

    #[test]
    fn fold_collisions_name_both_originals() {
        let named = |v: &[&str]| -> Vec<(Vec<u8>, String)> {
            v.iter()
                .map(|n| {
                    let mut f = n.as_bytes().to_vec();
                    fold_ascii(&mut f);
                    (f, n.to_string())
                })
                .collect()
        };
        let none: Vec<(Vec<u8>, String)> = Vec::new();
        assert_eq!(
            fold_collision(&named(&["a", "README", "b", "Readme"]), &none),
            Some(("README", "Readme"))
        );
        assert_eq!(
            fold_collision(&named(&["Readme"]), &named(&["README"])),
            Some(("README", "Readme"))
        );
        assert_eq!(
            fold_collision(&none, &named(&["Docs", "x", "DOCS"])),
            Some(("DOCS", "Docs"))
        );
        // Non-ASCII letters are not folded, so these stay distinct.
        assert_eq!(
            fold_collision(&named(&["É", "é", "Ａ", "ａ", "a"]), &none),
            None
        );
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

    #[test]
    fn same_bytes_compares_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("f"))
            .unwrap();
        // Larger than half the buffer so the comparison loops.
        let mut data = vec![7u8; 300];
        data.extend_from_slice(&[7u8; 300]);
        f.write_all(&data).unwrap();
        let mut buf = vec![0; 64];
        assert!(same_bytes(&mut f, 0, 300, 300, &mut buf).unwrap());
        f.seek(SeekFrom::Start(599)).unwrap();
        f.write_all(&[8]).unwrap();
        assert!(!same_bytes(&mut f, 0, 300, 300, &mut buf).unwrap());
    }
}
