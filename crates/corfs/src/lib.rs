//! Native CORFS driver: build archives, read them through one shared mmap or byte-range
//! requests ([`remote`]), extract them.
//!
//! The format itself (`spec/format.md`) lives in `corfs-core`; this crate only adds I/O.

mod extract;
mod reader;
pub mod remote;
mod writer;

pub use corfs_core::{Error as FormatError, Extent, Header};
pub use extract::extract;
pub use reader::{Archive, DirEntry, Entries, File, Metadata};
pub use writer::{ArchiveWriter, Dedup, Stats, WriteOptions, pack_dir};

use std::fmt;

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
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Format(e) | Error::Corrupt { cause: e, .. } => Some(e),
            Error::InvalidInput(_) | Error::Remote(_) => None,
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

/// Detects a path that is a directory prefix of another (spec §6: `a` and `a/b`
/// cannot coexist) over paths arriving in strictly increasing bytewise order.
///
/// Bytewise order does not make the two adjacent (`a` < `a.txt` < `a/b`), so it keeps
/// the earlier paths that are still string prefixes of the latest one. They form a
/// chain of prefixes, so the stack is bounded by the path length, not the file count.
#[derive(Default)]
struct ConflictCheck {
    stack: Vec<Vec<u8>>,
}

impl ConflictCheck {
    /// The earlier path that `path` would be beneath, if any.
    fn conflict(&self, path: &[u8]) -> Option<&[u8]> {
        self.stack
            .iter()
            .find(|e| path.starts_with(e) && path.get(e.len()) == Some(&b'/'))
            .map(Vec::as_slice)
    }

    fn push(&mut self, path: &[u8]) {
        while self.stack.last().is_some_and(|e| !path.starts_with(e)) {
            self.stack.pop();
        }
        self.stack.push(path.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::ConflictCheck;

    #[test]
    fn conflict_check() {
        let mut c = ConflictCheck::default();
        let mut run = |p: &str| {
            let r = c.conflict(p.as_bytes()).map(<[u8]>::to_vec);
            c.push(p.as_bytes());
            r
        };
        for p in ["a", "a.txt", "a.txt.x", "a0", "ab/x", "b/c", "b/d"] {
            assert_eq!(run(p), None, "{p}");
        }
        let mut c = ConflictCheck::default();
        for p in ["a", "a.txt", "a.txt.x"] {
            c.push(p.as_bytes());
        }
        assert_eq!(c.conflict(b"a/b"), Some(&b"a"[..]));
        let mut c = ConflictCheck::default();
        c.push(b"x/y");
        assert_eq!(c.conflict(b"x/y/z"), Some(&b"x/y"[..]));
        assert_eq!(c.conflict(b"x/yz"), None);
    }
}
