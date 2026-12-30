use super::RangeSource;
use crate::{Result, io_at};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod windows;

/// A [`RangeSource`] over a file, read with positioned reads (`pread`) instead of a
/// memory mapping.
///
/// Meant for archives on network file systems (NFS, SMB, EFS, ...): there a failed
/// read of a mapping is not an error but a signal (`SIGBUS`, or an exception on
/// Windows) that kills the process, while a positioned read fails with an I/O error.
/// [`Archive::open_unmapped`](crate::Archive::open_unmapped) opens an archive through
/// it (or pass it to [`Archive::open_remote`](crate::Archive::open_remote) for other
/// [`RemoteOptions`](super::RemoteOptions)); on a local disk prefer
/// [`Archive::open_mapped`](crate::Archive::open_mapped), which is faster. The library
/// does not guess which one a path needs: mapped drives and mount points cannot be
/// told apart reliably from a path, and a wrong guess would risk a crash.
///
/// The file's length is read once at [`open`](Self::open) and must match the
/// archive's header. The file must not be modified while it is open; a truncation is
/// reported as an I/O error (`UnexpectedEof`), and changed bytes are caught where a
/// CRC is checked (index blocks, [`Archive::get`](crate::Archive::get)).
pub struct FileSource {
    #[cfg(not(windows))]
    file: fs::File,
    #[cfg(windows)]
    file: windows::Handles,
    path: PathBuf,
    len: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<FileSource> {
        let file = fs::File::open(path).map_err(|e| io_at(path, e))?;
        let len = file.metadata().map_err(|e| io_at(path, e))?.len();
        #[cfg(windows)]
        let file = windows::Handles::new(file);
        Ok(FileSource {
            file,
            path: path.to_owned(),
            len,
        })
    }

    /// Fills `buf` from `offset`. On Unix `pread` leaves no shared cursor to guard, so
    /// threads read through one handle at the same time. On Windows the system runs the
    /// reads of one handle one after another, whatever offsets they name, so threads
    /// reading at the same time are given different handles (see `windows::Handles`).
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            self.file.with_idle(&self.path, |file| {
                windows::seek_read_exact(file, buf, offset)
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

impl RangeSource for FileSource {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        // Checked before allocating, so a range past the end (e.g. from a corrupt
        // extent) fails without a buffer of `len` bytes. A file truncated after open
        // is caught by the read itself.
        let end = offset.checked_add(len);
        let n = usize::try_from(len).ok();
        let (Some(n), Some(_)) = (n, end.filter(|&e| e <= self.len)) else {
            let msg = format!("range {offset}+{len} is past the end ({} bytes)", self.len);
            return Err(io_at(
                &self.path,
                io::Error::new(io::ErrorKind::UnexpectedEof, msg),
            ));
        };
        let mut buf = vec![0; n];
        self.read_exact_at(&mut buf, offset)
            .map_err(|e| io_at(&self.path, e))?;
        Ok(buf)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.read_range(0, max_len.min(self.len))
    }

    fn total_len(&self) -> Option<u64> {
        Some(self.len)
    }
}
