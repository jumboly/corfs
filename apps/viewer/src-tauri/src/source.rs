//! The two kinds of open archive, local (`corfs::Archive`, a memory map) and remote
//! (`corfs::RemoteArchive`, HTTP Range), behind the few operations the viewer needs.
//! Their APIs are nearly the same, but whole-file reads differ (a borrowed slice of the
//! mapping vs. an owned download), so file bytes go through [`Body`], which reads only
//! the range asked for.
//!
//! What needs a full scan (verify, extract, search) has no remote counterpart in the
//! library: [`Source::local`] refuses a remote archive with `NotForRemote`.

use crate::error::{AppError, AppResult, ErrorKind};
use corfs::remote::{RemoteArchive, RemoteFile};
use corfs::{Archive, Found, Header, ListKinds, Metadata};
use std::ops::ControlFlow;

#[derive(Clone)]
pub enum Source {
    Local(Archive),
    Remote(RemoteArchive),
}

impl From<Archive> for Source {
    fn from(a: Archive) -> Self {
        Source::Local(a)
    }
}

impl Source {
    pub fn header(&self) -> &Header {
        match self {
            Source::Local(a) => a.header(),
            Source::Remote(a) => a.header(),
        }
    }

    pub fn file_count(&self) -> u64 {
        match self {
            Source::Local(a) => a.file_count(),
            Source::Remote(a) => a.file_count(),
        }
    }

    pub fn block_count(&self) -> usize {
        match self {
            Source::Local(a) => a.block_count(),
            Source::Remote(a) => a.block_count(),
        }
    }

    pub fn index_bytes(&self) -> u64 {
        match self {
            Source::Local(a) => a.index_bytes(),
            Source::Remote(a) => a.index_bytes(),
        }
    }

    pub fn metadata(&self, path: &str) -> corfs::Result<Option<Metadata>> {
        match self {
            Source::Local(a) => a.metadata(path),
            Source::Remote(a) => a.metadata(path),
        }
    }

    pub fn lookup(&self, path: &str) -> corfs::Result<Option<Found>> {
        match self {
            Source::Local(a) => a.lookup(path),
            Source::Remote(a) => a.lookup(path),
        }
    }

    pub fn for_each_dir_entry_by_kind<B>(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> corfs::Result<ControlFlow<B>> {
        match self {
            Source::Local(a) => a.for_each_dir_entry_by_kind(dir, kinds, after, f),
            Source::Remote(a) => a.for_each_dir_entry_by_kind(dir, kinds, after, f),
        }
    }

    /// The local archive, for the operations that scan it whole.
    pub fn local(&self) -> AppResult<&Archive> {
        match self {
            Source::Local(a) => Ok(a),
            Source::Remote(_) => Err(AppError::new(
                ErrorKind::NotForRemote,
                "not available for a remote archive (it would read the whole archive)",
            )),
        }
    }

    /// File `path` (exact spelling as stored or as the archive compares names), or
    /// `None` when there is no such file. Nothing is read yet for a remote archive
    /// beyond the index.
    pub fn open(&self, path: &str) -> AppResult<Option<Body<'_>>> {
        Ok(match self {
            Source::Local(a) => a.get(path)?.map(Body::Local),
            Source::Remote(a) => a.open_file(path)?.map(Body::Remote),
        })
    }
}

/// An open file's bytes: a slice of the mapping, or a remote file read by range.
pub enum Body<'a> {
    Local(&'a [u8]),
    Remote(RemoteFile),
}

impl Body<'_> {
    pub fn len(&self) -> u64 {
        match self {
            Body::Local(d) => d.len() as u64,
            Body::Remote(f) => f.len(),
        }
    }

    /// `len` bytes from `start` (fewer at the end of the file; none past it). A remote
    /// file makes one request for exactly that range, so the caller bounds `len`.
    /// Not CRC-checked: a range cannot be (the CRC covers the whole file).
    pub fn read(&self, start: u64, len: u64) -> AppResult<Vec<u8>> {
        let end = start.saturating_add(len).min(self.len());
        if start >= end {
            return Ok(Vec::new());
        }
        match self {
            Body::Local(d) => {
                // In range: `end <= d.len()`, so both fit in usize.
                Ok(d.get(start as usize..end as usize)
                    .unwrap_or_default()
                    .to_vec())
            }
            Body::Remote(f) => {
                let n = usize::try_from(end - start)
                    .map_err(|_| AppError::new(ErrorKind::Io, "range too large"))?;
                let mut buf = vec![0u8; n];
                let got = f.read_at(start, &mut buf)?;
                buf.truncate(got);
                Ok(buf)
            }
        }
    }
}
