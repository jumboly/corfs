//! Native CORFS driver: build archives, read them ([`Archive`]) through one shared mmap
//! or byte-range requests ([`remote`]), alone or several as one ([`collection`]),
//! extract them.
//!
//! The format itself (`spec/format.md`) lives in `corfs-core`; this crate only adds I/O.

pub mod collection;
pub mod diff;
mod extract;
mod index;
mod merge;
mod pack;
mod progress;
mod reader;
pub mod remote;
mod tree;
mod writer;

pub use corfs_core::{Error as FormatError, Extent, Header, Kind};
pub use extract::{extract, extract_dir, extract_dir_with_progress};
pub use index::{DirEntry, Stat};
pub use merge::merge;
pub use pack::{DirSource, PackEntry, PackSource, pack_dir, pack_dir_with_progress, pack_source};
pub use progress::Progress;
pub use reader::{Archive, Entries, Entry, File};
pub use writer::{ArchiveWriter, Dedup, Stats, WriteOptions};

use std::fmt;
use std::io;
use std::path::Path;

/// Errors of every operation. A cancelled operation (see [`Progress`]) fails with an
/// `Io` error for which [`Error::is_cancelled`] is true.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The archive (or a path given for it) breaks the format.
    Format(FormatError),
    /// A format error found by `verify`/`extract`, with the block or path it was found at.
    Corrupt {
        at: String,
        cause: FormatError,
    },
    InvalidInput(String),
    /// A range request failed, or its source broke the [`remote::RangeSource`] contract.
    Remote(String),
    /// The operation needs a single local archive (see [`Archive`]); this one is read
    /// through range requests, or is a collection.
    Unsupported(&'static str),
    /// A collection's manifest is invalid, or an archive it names cannot be used: it is
    /// missing, or does not match its row (size, root CRC-32C, case mode). See
    /// `spec/collection.md`. A manifest of an unsupported version is instead
    /// [`Error::Corrupt`] with [`FormatError::UnsupportedVersion`].
    Collection(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::Format(e) => e.fmt(f),
            Error::Corrupt { at, cause } => write!(f, "{at}: {cause}"),
            Error::InvalidInput(s) => f.write_str(s),
            Error::Remote(s) => write!(f, "remote read failed: {s}"),
            Error::Unsupported(s) => f.write_str(s),
            Error::Collection(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Format(e) | Error::Corrupt { cause: e, .. } => Some(e),
            Error::InvalidInput(_)
            | Error::Remote(_)
            | Error::Unsupported(_)
            | Error::Collection(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<FormatError> for Error {
    fn from(e: FormatError) -> Self {
        Error::Format(e)
    }
}

/// An I/O error that names the file or directory it is about.
pub(crate) fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}
