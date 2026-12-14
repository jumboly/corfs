use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The input ends before the structure it claims to contain.
    Truncated,
    BadMagic,
    UnsupportedVersion(u32),
    /// Header flag bits this reader does not know (spec §3).
    UnsupportedFlags(u32),
    ChecksumMismatch,
    /// Structurally invalid archive data.
    Corrupt(&'static str),
    /// A path or key supplied by the caller (or builder input) breaks spec §6 / §4.
    InvalidPath(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated => f.write_str("truncated data"),
            Error::BadMagic => f.write_str("not a CORFS archive (bad magic)"),
            Error::UnsupportedVersion(v) => write!(f, "unsupported format version {v}"),
            Error::UnsupportedFlags(v) => {
                write!(
                    f,
                    "unsupported header flags {v:#x} (archive needs a newer reader)"
                )
            }
            Error::ChecksumMismatch => f.write_str("CRC-32C mismatch"),
            Error::Corrupt(why) => write!(f, "corrupt archive: {why}"),
            Error::InvalidPath(why) => write!(f, "invalid path: {why}"),
        }
    }
}

impl std::error::Error for Error {}
