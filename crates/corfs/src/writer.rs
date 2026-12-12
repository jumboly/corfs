use crate::{ConflictCheck, Error, Result};
use corfs_core::{
    Extent, HEADER_LEN, Header, MAX_BLOCK_LEN, MAX_PATH_LEN, TableBuilder, crc32c, crc32c_append,
    validate_path,
};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const BUF_LEN: usize = 256 << 10;
/// Largest growth of a table by one entry: extent + restart slot + two 2-byte varints + key.
const MAX_ENTRY_LEN: usize = 20 + 4 + 4 + MAX_PATH_LEN;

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
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            dedup: Dedup::None,
            block_size: 64 << 10,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub files: u64,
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
                Err(e) => return Err(e),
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

/// Builds an archive from paths supplied in strictly increasing bytewise order.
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
    last: Vec<u8>,
    conflicts: ConflictCheck,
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
        let mut out = BufWriter::with_capacity(BUF_LEN, out);
        // Zeros until `finish`: an interrupted build never carries a valid header.
        out.write_all(&[0; HEADER_LEN])?;
        let idx = BufWriter::with_capacity(BUF_LEN, idx);
        Ok(ArchiveWriter {
            dst: dst.to_path_buf(),
            opts,
            out,
            idx,
            out_tmp,
            _idx_tmp: idx_tmp,
            idx_len: 0,
            pos: HEADER_LEN as u64,
            block: TableBuilder::new(),
            roots: Vec::new(),
            last: Vec::new(),
            conflicts: ConflictCheck::default(),
            dedup: HashMap::new(),
            parent: Vec::new(),
            buf: vec![0; BUF_LEN],
            poisoned: false,
            stats: Stats::default(),
            #[cfg(test)]
            force_hash: false,
        })
    }

    /// Adds one file. Paths must arrive in strictly increasing bytewise order.
    /// A rejected path leaves the writer usable; an I/O error does not.
    pub fn add(&mut self, path: &str, data: &mut dyn Read) -> Result<()> {
        if self.poisoned {
            return Err(Error::InvalidInput(
                "writer failed earlier; start over".into(),
            ));
        }
        let key = path.as_bytes();
        validate_path(key)?;
        if !self.last.is_empty() && key <= self.last.as_slice() {
            return Err(Error::InvalidInput(format!(
                "{path}: paths must be added in strictly increasing bytewise order (after {})",
                String::from_utf8_lossy(&self.last)
            )));
        }
        if let Some(c) = self.conflicts.conflict(key) {
            return Err(Error::InvalidInput(format!(
                "{path}: conflicts with file {} (a path cannot be both a file and a directory)",
                String::from_utf8_lossy(c)
            )));
        }
        self.poisoned = true;
        let extent = self.write_data(key, data)?;
        self.conflicts.push(key);
        self.last.clear();
        self.last.extend_from_slice(key);
        self.block.push(key, extent)?;
        if self.block.encoded_len() >= self.opts.block_size {
            self.close_block()?;
        }
        self.stats.files += 1;
        self.poisoned = false;
        Ok(())
    }

    fn write_data(&mut self, key: &[u8], data: &mut dyn Read) -> Result<Extent> {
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
        if self.opts.dedup == Dedup::Directory {
            let parent = key
                .iter()
                .rposition(|&b| b == b'/')
                .map_or(&key[..0], |i| &key[..i]);
            if parent != self.parent.as_slice() {
                self.dedup.clear();
                self.parent.clear();
                self.parent.extend_from_slice(parent);
            }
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
        if self.poisoned {
            return Err(Error::InvalidInput(
                "writer failed earlier; start over".into(),
            ));
        }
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
        self.out.write_all(&root)?;
        let root_extent = Extent {
            offset: data_end + self.idx_len,
            length: root.len() as u64,
            crc32c: crc32c(&root),
        };
        let archive_length = root_extent.offset + root_extent.length;
        let mut out = self.out.into_inner().map_err(|e| e.into_error())?;
        // A deduplicated file at the very end was written and then given back; drop its bytes.
        out.set_len(archive_length)?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(
            &Header {
                archive_length,
                file_count: self.stats.files,
                root: root_extent,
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
                fs::rename(&self.out_tmp.path, &self.dst)?;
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

/// Packs every regular file under `src` into a new archive at `dst`.
///
/// Walks depth first, sorting each directory by `name` (`name + "/"` for a
/// directory), which yields global bytewise path order without a global sort and
/// holds one directory listing per depth level. Empty directories are dropped
/// (the format cannot represent them); symlinks, special files and non-UTF-8
/// names are errors rather than silent omissions.
pub fn pack_dir(src: &Path, dst: &Path, opts: WriteOptions) -> Result<Stats> {
    // The temp file is created next to `dst`; inside `src` the walk would read the
    // archive into itself.
    let dst_dir = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if fs::canonicalize(dst_dir)?.starts_with(fs::canonicalize(src)?) {
        return Err(Error::InvalidInput(format!(
            "{}: the archive must not be created inside the source directory",
            dst.display()
        )));
    }
    let mut w = ArchiveWriter::create(dst, opts)?;
    let mut prefix = String::new();
    walk(&mut w, src, &mut prefix)?;
    w.finish()
}

fn walk(w: &mut ArchiveWriter, dir: &Path, prefix: &mut String) -> Result<()> {
    let mut entries = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().into_string().map_err(|n| {
            Error::InvalidInput(format!("{}: file name is not UTF-8", dir.join(n).display()))
        })?;
        // `file_type` does not follow symlinks, so a link is reported as one.
        let ft = e.file_type()?;
        let is_dir = if ft.is_dir() {
            true
        } else if ft.is_file() {
            false
        } else {
            return Err(Error::InvalidInput(format!(
                "{}: not a regular file or directory (symlinks and special files are not supported)",
                e.path().display()
            )));
        };
        let mut key = name.clone();
        if is_dir {
            key.push('/');
        }
        entries.push((key, name, is_dir));
    }
    entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (_, name, is_dir) in entries {
        let len = prefix.len();
        prefix.push_str(&name);
        let path = dir.join(&name);
        if is_dir {
            prefix.push('/');
            walk(w, &path, prefix)?;
        } else {
            let mut f = fs::File::open(&path)?;
            w.add(prefix, &mut f).map_err(|e| match e {
                Error::Io(io) => Error::Io(io::Error::new(
                    io.kind(),
                    format!("{}: {io}", path.display()),
                )),
                other => other,
            })?;
        }
        prefix.truncate(len);
    }
    Ok(())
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
        assert_eq!(a.get("a").unwrap(), Some(&b"same-len-1"[..]));
        assert_eq!(a.get("b").unwrap(), Some(&b"same-len-2"[..]));
        assert_eq!(a.get("c").unwrap(), Some(&b"same-len-1"[..]));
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
