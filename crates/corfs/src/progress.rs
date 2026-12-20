//! Progress reports and cancellation for the long-running operations
//! ([`pack_dir_with_progress`](crate::pack_dir_with_progress),
//! [`Archive::verify_with_progress`](crate::Archive::verify_with_progress),
//! [`extract_dir_with_progress`](crate::extract_dir_with_progress)).

use crate::{Error, Result};
use std::fmt;
use std::io;
use std::ops::ControlFlow;

/// A snapshot handed to a progress callback. Everything is borrowed or copied from the
/// operation's own state, so building one costs nothing per entry.
///
/// **When the callback runs:** once after every entry (file or directory) is done, and
/// in between while a large file is processed, after each further 1 MiB or so, so that
/// a multi-gigabyte file shows movement and can be cancelled part way. Calls can be very
/// frequent (once per small file); a callback that displays something should throttle
/// itself, e.g. by time. Returning `Break` stops the operation before its next step and
/// makes it fail with an error for which [`Error::is_cancelled`] is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress<'a> {
    /// Files done so far (directories are not counted).
    pub files: u64,
    /// File bytes done so far (read, checked or written), including part of the
    /// current file.
    pub bytes: u64,
    /// Files the operation expects in all, where that is known without extra work:
    /// the header's file count for verifying or extracting a whole archive, the sum of
    /// the inputs' headers for merging, `None` for a subtree and for packing a tree
    /// (which is not counted ahead, since listing a large tree twice costs as much as
    /// the listing itself).
    pub total_files: Option<u64>,
    /// The archive path of the entry being processed or just finished. Packing
    /// reports it as the source spells it, so that the user can find the file even
    /// when a case-insensitive archive stores it in lower case.
    pub path: &'a str,
}

/// Bytes between two progress reports within one file. Large enough that the call costs
/// nothing next to reading or checksumming the bytes, small enough that a slow disk still
/// reports several times a second.
pub(crate) const CHUNK: usize = 1 << 20;

/// What a cancelled operation carries inside its `Error::Io`.
#[derive(Debug)]
struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The error of a cancelled operation. Carried in `Error::Io` rather than a variant of
/// its own so that adding cancellation keeps `Error` source-compatible for code that
/// matches it exhaustively.
pub(crate) fn cancelled_io() -> io::Error {
    io::Error::other(Cancelled)
}

pub(crate) fn is_cancelled_io(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|r| r.is::<Cancelled>())
}

impl Error {
    /// Whether this error means that a progress callback asked the operation to stop.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Io(e) if is_cancelled_io(e))
    }
}

/// The counters of one operation and its callback.
pub(crate) struct Reporter<F> {
    f: F,
    files: u64,
    bytes: u64,
    total_files: Option<u64>,
}

impl<F: FnMut(&Progress<'_>) -> ControlFlow<()>> Reporter<F> {
    pub fn new(f: F, total_files: Option<u64>) -> Self {
        Reporter {
            f,
            files: 0,
            bytes: 0,
            total_files,
        }
    }

    pub fn report(&mut self, path: &str) -> Result<()> {
        let p = Progress {
            files: self.files,
            bytes: self.bytes,
            total_files: self.total_files,
            path,
        };
        match (self.f)(&p) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => Err(Error::Io(cancelled_io())),
        }
    }

    /// A file is done.
    pub fn file(&mut self, path: &str) -> Result<()> {
        self.files += 1;
        self.report(path)
    }

    /// `n` more bytes of the file at `path`; reports when `more` of it follow (the end
    /// of a file is reported by [`file`](Self::file)).
    pub fn bytes(&mut self, n: usize, path: &str, more: bool) -> Result<()> {
        self.bytes += n as u64;
        if more { self.report(path) } else { Ok(()) }
    }

    /// Counts bytes without reporting (the caller reports at its own pace).
    pub fn add_bytes(&mut self, n: usize) {
        self.bytes += n as u64;
    }
}
