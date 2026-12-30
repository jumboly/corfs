//! The block device layer: a volume or disk as random-access bytes. The NTFS layer only
//! sees [`Device`], so a VHD, a VHDX or a raw image all plug in the same way.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Random-access reads of a fixed-size byte range (a whole disk, or a volume on it).
// Nothing asks whether a device is empty: an empty one fails as "not NTFS".
#[allow(clippy::len_without_is_empty)]
// Send: the NTFS layer shares a device between threads behind a lock.
pub trait Device: Send {
    /// Size in bytes.
    fn len(&self) -> u64;

    /// Fills `buf` from `offset`. A range that does not lie within [`Device::len`] is
    /// an error, never a short read.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// The logical sector size: the unit of partition table addresses (LBAs).
    fn sector_size(&self) -> u64 {
        512
    }
}

impl<D: Device + ?Sized> Device for Box<D> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_exact_at(offset, buf)
    }
    fn sector_size(&self) -> u64 {
        (**self).sector_size()
    }
}

pub(crate) fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Checks that `len` bytes at `offset` lie within `size`.
pub(crate) fn check_range(offset: u64, len: usize, size: u64) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("read of {len} bytes at {offset} is past the end ({size} bytes)"),
        )),
    }
}

/// Opens an image for reading. On Windows, in a mode that no program holding it open for
/// writing (as the system does while it is attached) agrees with, before or after: blocks
/// moving under the reader would give wrong data rather than an error.
pub(crate) fn open_image(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        const FILE_SHARE_READ: u32 = 1;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut opts, FILE_SHARE_READ);
        opts.open(path).map_err(|e| match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) => io::Error::new(
                e.kind(),
                "another program can write to it (is the image attached?): detach it first",
            ),
            _ => e,
        })
    }
    #[cfg(not(windows))]
    opts.open(path)
}

/// Positional read of a file, without moving a shared cursor.
pub(crate) fn read_file_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// A plain file holding a disk or volume byte for byte (a `dd` image).
pub struct ImageFile {
    file: File,
    len: u64,
}

impl ImageFile {
    pub fn new(file: File) -> io::Result<ImageFile> {
        let len = file.metadata()?.len();
        Ok(ImageFile { file, len })
    }
}

impl Device for ImageFile {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        read_file_at(&self.file, offset, buf)
    }
}

/// A window of a device: a partition of a disk.
pub struct Slice<D> {
    inner: D,
    start: u64,
    len: u64,
}

impl<D: Device> Slice<D> {
    /// Fails when the window does not lie within `inner`.
    pub fn new(inner: D, start: u64, len: u64) -> io::Result<Slice<D>> {
        match start.checked_add(len) {
            Some(end) if end <= inner.len() => Ok(Slice { inner, start, len }),
            _ => Err(invalid(format!(
                "partition at {start} of {len} bytes is past the end of the disk ({} bytes)",
                inner.len()
            ))),
        }
    }
}

impl<D: Device> Device for Slice<D> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        // Cannot overflow: offset + len <= self.len and start + self.len <= inner.len().
        self.inner.read_exact_at(self.start + offset, buf)
    }
    fn sector_size(&self) -> u64 {
        self.inner.sector_size()
    }
}

/// Size of a cached block: a small file's clusters usually come with the block that
/// holds its neighbours.
const BLOCK: u64 = 64 << 10;
/// Cached blocks. More than one, because the NTFS layer interleaves file records and
/// index blocks (the same few blocks again and again) with the data of the file read.
const BLOCKS: usize = 32;

/// A [`Device`] with a small cache of recently read blocks: the NTFS layer reads one
/// 1 KiB file record or 4 KiB index block at a time, and neighbouring records (files of
/// one directory) usually lie in the same block. Reads of a block or more bypass it.
pub struct Cache<D> {
    dev: D,
    /// Most recently used first: (block index, bytes).
    blocks: Vec<(u64, Vec<u8>)>,
}

impl<D: Device> Cache<D> {
    pub fn new(dev: D) -> Cache<D> {
        Cache {
            dev,
            blocks: Vec::with_capacity(BLOCKS),
        }
    }

    /// The cached block `index`, read from the device if it is not cached.
    fn block(&mut self, index: u64) -> io::Result<&[u8]> {
        if let Some(i) = self.blocks.iter().position(|(b, _)| *b == index) {
            let hit = self.blocks.remove(i);
            self.blocks.insert(0, hit);
        } else {
            let start = index * BLOCK;
            let len = BLOCK.min(self.dev.len().saturating_sub(start)) as usize;
            let mut buf = if self.blocks.len() >= BLOCKS {
                // Reuse the least recently used block's allocation.
                self.blocks.pop().map(|(_, b)| b).unwrap_or_default()
            } else {
                Vec::new()
            };
            buf.resize(len, 0);
            self.dev.read_exact_at(start, &mut buf)?;
            self.blocks.insert(0, (index, buf));
        }
        Ok(self
            .blocks
            .first()
            .map(|(_, b)| b.as_slice())
            .unwrap_or_default())
    }
}

impl<D: Device> Device for Cache<D> {
    fn len(&self) -> u64 {
        self.dev.len()
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.dev.len())?;
        if buf.len() as u64 >= BLOCK {
            return self.dev.read_exact_at(offset, buf);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let block = self.block(pos / BLOCK)?;
            let src = block.get((pos % BLOCK) as usize..).unwrap_or_default();
            let n = src.len().min(buf.len() - done);
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf[done..done + n].copy_from_slice(&src[..n]);
            done += n;
        }
        Ok(())
    }

    fn sector_size(&self) -> u64 {
        self.dev.sector_size()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A device in memory.
    pub struct Mem(pub Vec<u8>);

    impl Device for Mem {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            check_range(offset, buf.len(), self.len())?;
            let at = offset as usize;
            buf.copy_from_slice(&self.0[at..at + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn cache_reads_across_blocks_and_refuses_reads_past_the_end() {
        let data: Vec<u8> = (0..(BLOCK as usize * 3 + 100)).map(|i| i as u8).collect();
        let mut c = Cache::new(Mem(data.clone()));
        let mut buf = vec![0; 30];
        c.read_exact_at(BLOCK - 10, &mut buf).unwrap();
        assert_eq!(buf, data[BLOCK as usize - 10..BLOCK as usize + 20]);
        let mut tail = vec![0; 50];
        c.read_exact_at(data.len() as u64 - 50, &mut tail).unwrap();
        assert_eq!(tail, data[data.len() - 50..]);
        let mut big = vec![0; BLOCK as usize + 1];
        c.read_exact_at(5, &mut big).unwrap();
        assert_eq!(big, data[5..BLOCK as usize + 6]);
        assert!(c.read_exact_at(data.len() as u64 - 1, &mut [0; 2]).is_err());
        assert!(c.read_exact_at(u64::MAX, &mut [0; 2]).is_err());
    }

    #[test]
    fn slice_refuses_reads_outside_it() {
        let mut s = Slice::new(Mem(vec![1; 100]), 10, 50).unwrap();
        let mut buf = [0; 10];
        assert!(s.read_exact_at(45, &mut buf).is_err());
        assert!(s.read_exact_at(u64::MAX - 2, &mut buf).is_err());
        s.read_exact_at(40, &mut buf).unwrap();
        assert!(Slice::new(Mem(vec![0; 10]), 5, 6).is_err());
        assert!(Slice::new(Mem(vec![0; 10]), u64::MAX, 2).is_err());
    }
}
