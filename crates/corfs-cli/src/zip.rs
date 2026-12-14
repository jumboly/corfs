//! Just enough of a ZIP reader for `--expand zip`: the central directory (with ZIP64),
//! and stored or deflated entries, checked against their sizes and CRC-32.
//!
//! Written here rather than taken from the `zip` crate because packing must refuse
//! what that crate smooths over: it keeps only the last of two entries with the same
//! name (its map of names replaces the first), so a duplicate would silently vanish,
//! and it decodes names that are not UTF-8 as CP437, while packing must know the raw
//! bytes to decode them as asked or stop. What remains is small: the inflater and the
//! CRC come from `flate2` and `crc32fast`.
//!
//! Every offset and length read from the file is checked against the file's length
//! with checked arithmetic, so a damaged archive is an error, never a panic or a huge
//! allocation.

use flate2::read::DeflateDecoder;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

/// One central directory record, with what packing needs.
pub struct Entry {
    /// The name as stored (its encoding is for the caller to decide).
    pub name: Vec<u8>,
    /// General purpose flag bit 11: the name is UTF-8.
    pub utf8: bool,
    /// General purpose flag bit 0 (or bit 6, strong encryption).
    pub encrypted: bool,
    pub method: u16,
    /// A Unix symbolic link, by the external attributes of an entry made on Unix.
    pub symlink: bool,
    pub crc: u32,
    pub compressed: u64,
    pub size: u64,
    /// Offset of the local file header.
    pub offset: u64,
}

pub const STORED: u16 = 0;
pub const DEFLATED: u16 = 8;

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD_LEN: u64 = 22;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: u64 = 20;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;
const LOCAL_LEN: u64 = 30;
/// The end of central directory record is followed by a comment of at most 64 KiB.
const MAX_COMMENT: u64 = 0xFFFF;

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

fn u16_at(b: &[u8], at: usize) -> io::Result<u16> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| bad("truncated record"))
}

fn u32_at(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| bad("truncated record"))
}

fn u64_at(b: &[u8], at: usize) -> io::Result<u64> {
    let lo = u32_at(b, at)?;
    let hi = u32_at(b, at + 4)?;
    Ok(u64::from(lo) | (u64::from(hi) << 32))
}

fn read_at(f: &File, at: u64, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| bad("record too large"))?;
    let mut r = f;
    r.seek(SeekFrom::Start(at))?;
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Reads the central directory: every entry, in the directory's order. Memory is the
/// directory's size (names included), which is the memory `--expand zip` documents.
pub fn read_directory(f: &File) -> io::Result<Vec<Entry>> {
    let file_len = f.metadata()?.len();
    if file_len < EOCD_LEN {
        return Err(bad("too short for a ZIP archive"));
    }
    // The end record is the last 22 bytes plus a comment; search backwards for its
    // signature and take the first record whose comment reaches exactly to the end.
    let tail_len = file_len.min(EOCD_LEN + MAX_COMMENT);
    let tail = read_at(f, file_len - tail_len, tail_len)?;
    let mut eocd = None;
    for i in (0..=tail.len() - EOCD_LEN as usize).rev() {
        if u32_at(&tail, i)? == EOCD_SIG
            && i + EOCD_LEN as usize + usize::from(u16_at(&tail, i + 20)?) == tail.len()
        {
            eocd = Some(i);
            break;
        }
    }
    let i = eocd.ok_or_else(|| bad("no end of central directory record"))?;
    let eocd_at = file_len - tail_len + i as u64;
    let mut count = u64::from(u16_at(&tail, i + 10)?);
    let mut cd_len = u64::from(u32_at(&tail, i + 12)?);
    let mut cd_at = u64::from(u32_at(&tail, i + 16)?);
    // A ZIP64 archive keeps the real values in the ZIP64 end record, found through the
    // locator right before the end record.
    if eocd_at >= ZIP64_LOCATOR_LEN {
        let loc = read_at(f, eocd_at - ZIP64_LOCATOR_LEN, ZIP64_LOCATOR_LEN)?;
        if u32_at(&loc, 0)? == ZIP64_LOCATOR_SIG {
            let at = u64_at(&loc, 8)?;
            if at.checked_add(56).is_none_or(|end| end > eocd_at) {
                return Err(bad("ZIP64 end record out of range"));
            }
            let rec = read_at(f, at, 56)?;
            if u32_at(&rec, 0)? != ZIP64_EOCD_SIG {
                return Err(bad("bad ZIP64 end record signature"));
            }
            count = u64_at(&rec, 32)?;
            cd_len = u64_at(&rec, 40)?;
            cd_at = u64_at(&rec, 48)?;
        }
    }
    if cd_at.checked_add(cd_len).is_none_or(|end| end > eocd_at) {
        return Err(bad("central directory out of range"));
    }
    let cd = read_at(f, cd_at, cd_len)?;
    // At most one entry per 46 bytes: a count beyond that is damage, not a reason to
    // reserve memory for it.
    if count > cd_len / 46 {
        return Err(bad("more entries than the central directory can hold"));
    }
    let mut entries = Vec::with_capacity(count as usize);
    let mut p = 0usize;
    for _ in 0..count {
        if u32_at(&cd, p)? != CENTRAL_SIG {
            return Err(bad("bad central directory record signature"));
        }
        let made_by = u16_at(&cd, p + 4)?;
        let flags = u16_at(&cd, p + 8)?;
        let method = u16_at(&cd, p + 10)?;
        let crc = u32_at(&cd, p + 16)?;
        let mut compressed = u64::from(u32_at(&cd, p + 20)?);
        let mut size = u64::from(u32_at(&cd, p + 24)?);
        let name_len = usize::from(u16_at(&cd, p + 28)?);
        let extra_len = usize::from(u16_at(&cd, p + 30)?);
        let comment_len = usize::from(u16_at(&cd, p + 32)?);
        let external = u32_at(&cd, p + 38)?;
        let mut offset = u64::from(u32_at(&cd, p + 42)?);
        let name_at = p + 46;
        let extra_at = name_at + name_len;
        let next = extra_at + extra_len + comment_len;
        let name = cd
            .get(name_at..extra_at)
            .ok_or_else(|| bad("truncated record"))?
            .to_vec();
        let extra = cd
            .get(extra_at..extra_at + extra_len)
            .ok_or_else(|| bad("truncated record"))?;
        // ZIP64 extended information (0x0001) holds, in this order, those of the
        // sizes and the offset that are 0xFFFFFFFF in the record.
        let mut q = 0;
        while q + 4 <= extra.len() {
            let id = u16_at(extra, q)?;
            let len = usize::from(u16_at(extra, q + 2)?);
            let data = extra
                .get(q + 4..q + 4 + len)
                .ok_or_else(|| bad("truncated extra field"))?;
            if id == 1 {
                let mut r = 0;
                for v in [&mut size, &mut compressed, &mut offset] {
                    if *v == 0xFFFF_FFFF {
                        *v = u64_at(data, r)?;
                        r += 8;
                    }
                }
            }
            q += 4 + len;
        }
        // Unix (host 3) keeps the file type in the upper half of the external attributes.
        let symlink = made_by >> 8 == 3 && (external >> 16) & 0o170000 == 0o120000;
        entries.push(Entry {
            name,
            utf8: flags & 0x0800 != 0,
            encrypted: flags & 0x0041 != 0,
            method,
            symlink,
            crc,
            compressed,
            size,
            offset,
        });
        p = next;
    }
    Ok(entries)
}

/// Reads the contents of `e` (stored or deflated; the caller rejects anything else).
/// The reader fails, rather than ending, when the data is not exactly `e.size` bytes
/// with the CRC-32 of the directory, so a damaged entry never reads as complete.
pub fn open<'a>(f: &'a File, e: &Entry) -> io::Result<impl Read + 'a> {
    let file_len = f.metadata()?.len();
    let header = read_at(f, e.offset, LOCAL_LEN)?;
    if u32_at(&header, 0)? != LOCAL_SIG {
        return Err(bad("bad local header signature"));
    }
    let start =
        e.offset + LOCAL_LEN + u64::from(u16_at(&header, 26)?) + u64::from(u16_at(&header, 28)?);
    if start
        .checked_add(e.compressed)
        .is_none_or(|end| end > file_len)
    {
        return Err(bad("entry data out of range"));
    }
    let mut r = f;
    r.seek(SeekFrom::Start(start))?;
    let raw = BufReader::new(r).take(e.compressed);
    let inner: Box<dyn Read + 'a> = match e.method {
        STORED => Box::new(raw),
        DEFLATED => Box::new(DeflateDecoder::new(raw)),
        m => return Err(bad(format!("compression method {m} is not supported"))),
    };
    Ok(Checked {
        inner,
        crc: crc32fast::Hasher::new(),
        read: 0,
        size: e.size,
        expected: e.crc,
    })
}

struct Checked<'a> {
    inner: Box<dyn Read + 'a>,
    crc: crc32fast::Hasher,
    read: u64,
    size: u64,
    expected: u32,
}

impl Read for Checked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // One byte more than is left, so that data longer than declared shows up
        // without inflating all of it (a bomb's declared size is a lie).
        let left = self.size - self.read;
        let want = buf
            .len()
            .min(usize::try_from(left.saturating_add(1)).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n as u64 > left {
            return Err(bad("entry is longer than its declared size"));
        }
        self.read += n as u64;
        self.crc.update(&buf[..n]);
        if n == 0 && want > 0 {
            if self.read != self.size {
                return Err(bad("entry is shorter than its declared size"));
            }
            if self.crc.clone().finalize() != self.expected {
                return Err(bad("CRC-32 mismatch"));
            }
        }
        Ok(n)
    }
}
