//! Sorted `key -> Extent` table shared by the root table and index blocks (spec §4).
//!
//! Lookups work on tables that passed only [`Table::parse`]; on corrupt data they
//! may return an error or a wrong answer, but every access is bounds-checked and
//! every loop is bounded, so they never panic or hang.

use crate::header::{EXTENT_LEN, Extent};
use crate::{Error, Result};

pub const RESTART_INTERVAL: usize = 16;
/// Longest key (spec §4.3): a 4095-byte path plus its kind byte.
pub const MAX_KEY_LEN: usize = 4096;
const MAX_VARINT: usize = MAX_KEY_LEN;

/// Borrowed view of an encoded table.
#[derive(Debug, Clone, Copy)]
pub struct Table<'a> {
    n: usize,
    extents: &'a [u8],
    restarts: &'a [u8],
    keys: &'a [u8],
}

impl<'a> Table<'a> {
    /// O(1): reads the two counts and checks the exact length equation of spec §4.1.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let n = u32::from_le_bytes(array(bytes, 0).ok_or(Error::Truncated)?);
        let k = u32::from_le_bytes(array(bytes, 4).ok_or(Error::Truncated)?);
        let (n, k) = (u64::from(n), u64::from(k));
        let r = n.div_ceil(RESTART_INTERVAL as u64);
        // Cannot overflow u64 (n, k < 2^32); done in u64 because usize may be 32-bit.
        let total = 8 + 20 * n + 4 * r + k;
        let len = bytes.len() as u64;
        if len < total {
            return Err(Error::Truncated);
        }
        if len > total {
            return Err(Error::Corrupt("table length mismatch"));
        }
        // total == bytes.len(), so every part below fits in usize.
        let n = to_usize(n)?;
        let ext_len = to_usize(20 * n as u64)?;
        let rst_len = to_usize(4 * r)?;
        let body = bytes.get(8..).ok_or(Error::Truncated)?;
        let (extents, rest) = split(body, ext_len)?;
        let (restarts, keys) = split(rest, rst_len)?;
        Ok(Table {
            n,
            extents,
            restarts,
            keys,
        })
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn extent(&self, i: usize) -> Result<Extent> {
        let start = i
            .checked_mul(EXTENT_LEN)
            .ok_or(Error::Corrupt("entry index out of range"))?;
        array::<EXTENT_LEN>(self.extents, start)
            .map(|b| Extent::decode(&b))
            .ok_or(Error::Corrupt("entry index out of range"))
    }

    /// First index whose key is `>= key` (`len()` if none).
    pub fn lower_bound(&self, key: &[u8]) -> Result<usize> {
        Ok(self.seek(key)?.0)
    }

    /// Exact-match lookup.
    pub fn get(&self, key: &[u8]) -> Result<Option<Extent>> {
        match self.seek(key)? {
            (i, Seek::Equal) => self.extent(i).map(Some),
            _ => Ok(None),
        }
    }

    /// Last index whose key is `<= key`: the block that may hold `key` (spec §5).
    pub fn floor(&self, key: &[u8]) -> Result<Option<usize>> {
        Ok(match self.seek(key)? {
            (i, Seek::Equal) => Some(i),
            (i, _) => i.checked_sub(1),
        })
    }

    /// Sequential decoder starting at entry `start` (`start >= len()` yields nothing).
    pub fn cursor(&self, start: usize) -> Result<Cursor<'a>> {
        let mut c = Cursor {
            table: *self,
            index: self.n,
            pos: 0,
            key: Vec::new(),
        };
        if start >= self.n {
            return Ok(c);
        }
        let j = start / RESTART_INTERVAL;
        c.index = j * RESTART_INTERVAL;
        c.pos = self.restart(j)?;
        // At most 15 entries are skipped, so this is bounded.
        while c.index < start {
            c.next_key()?;
        }
        Ok(c)
    }

    /// Full O(n) structural check of spec §4. Extent ranges are not checked here
    /// because a table does not know the archive length; use [`Extent::check_within`].
    pub fn validate(&self) -> Result<()> {
        // The loop compares each restart with the position reached by decoding, but the
        // cursor itself starts at restart 0, so that one must be pinned to the region start
        // here; otherwise bytes before the first key would pass (spec §4.3: keys are contiguous).
        if self.n > 0 && self.restart(0)? != 0 {
            return Err(Error::Corrupt("restart offset does not match key position"));
        }
        let mut c = self.cursor(0)?;
        let mut prev: Vec<u8> = Vec::new();
        for i in 0..self.n {
            if i % RESTART_INTERVAL == 0 && self.restart(i / RESTART_INTERVAL)? != c.pos {
                return Err(Error::Corrupt("restart offset does not match key position"));
            }
            // Read the raw `shared` before decoding: the cursor only exposes the full key.
            let (shared, _, _) = decode_entry(self.keys, c.pos)?;
            let (key, _) = c.next()?.ok_or(Error::Corrupt("missing entry"))?;
            if i > 0 && key <= prev.as_slice() {
                return Err(Error::Corrupt("keys not strictly increasing"));
            }
            // Spec §4.3: a non-minimal `shared` would give the same table two encodings.
            if i % RESTART_INTERVAL != 0 && shared != common_prefix_len(&prev, key) {
                return Err(Error::Corrupt(
                    "shared length is not the longest common prefix",
                ));
            }
            prev.clear();
            prev.extend_from_slice(key);
        }
        if c.pos != self.keys.len() {
            return Err(Error::Corrupt("trailing bytes in key region"));
        }
        Ok(())
    }

    fn restart_count(&self) -> usize {
        self.restarts.len() / 4
    }

    fn restart(&self, j: usize) -> Result<usize> {
        let at = j
            .checked_mul(4)
            .ok_or(Error::Corrupt("restart index out of range"))?;
        let v = u32::from_le_bytes(
            array(self.restarts, at).ok_or(Error::Corrupt("restart index out of range"))?,
        );
        to_usize(u64::from(v))
    }

    /// Key at restart `j`, readable in place because its `shared` is 0.
    fn restart_key(&self, j: usize) -> Result<&'a [u8]> {
        let (shared, suffix, _) = decode_entry(self.keys, self.restart(j)?)?;
        if shared != 0 {
            return Err(Error::Corrupt("non-zero shared length at restart"));
        }
        check_key_len(suffix.len())?;
        Ok(suffix)
    }

    /// [`lower_bound(key)`](Self::lower_bound) and how the key at that position relates
    /// to `key`, found in the same pass: re-reading the key afterwards would decode its
    /// restart run a second time.
    pub fn seek(&self, key: &[u8]) -> Result<(usize, Seek)> {
        let r = self.restart_count();
        if self.n == 0 || r == 0 {
            return Ok((0, Seek::Past));
        }
        // Index arithmetic below cannot overflow: parse guarantees n <= bytes.len() / 20.
        // First restart whose key is >= `key`.
        let (mut lo, mut hi) = (0, r);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.restart_key(mid)? < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 0 {
            // The answer is inside the run that starts at restart lo-1, or is restart lo itself.
            // The run is compared with `key` without rebuilding its keys (no copies, no
            // allocation). With `m` the length of the common prefix of `key` and the previous
            // key, which is < `key`: a key sharing more than `m` bytes with the previous one
            // has the same byte where that one differs from `key`, so it is < `key` too; any
            // other key agrees with `key` on its `shared` bytes and is decided by its suffix.
            // This relies on `shared` being the longest common prefix (spec §4.3); on a
            // corrupt table the answer may be wrong, but every slice stays in bounds.
            let start = (lo - 1) * RESTART_INTERVAL;
            let mut pos = self.restart(lo - 1)?;
            let (mut m, mut prev_len) = (0, 0);
            for i in start..self.n.min(start + RESTART_INTERVAL) {
                let (shared, suffix, next) = decode_entry(self.keys, pos)?;
                if i == start && shared != 0 {
                    return Err(Error::Corrupt("non-zero shared length at restart"));
                }
                if shared > prev_len {
                    return Err(Error::Corrupt("shared length exceeds previous key"));
                }
                // Both are <= 4096, so the sum cannot overflow.
                prev_len = shared + suffix.len();
                check_key_len(prev_len)?;
                pos = next;
                if shared > m {
                    continue;
                }
                // `shared <= m <= key.len()`, so `get` always succeeds here.
                let rest = key.get(shared..).unwrap_or_default();
                let c = common_prefix_len(suffix, rest);
                m = shared + c;
                match (suffix.get(c), rest.get(c)) {
                    (None, None) => return Ok((i, Seek::Equal)),
                    (Some(_), None) => return Ok((i, Seek::Extends)),
                    (Some(a), Some(b)) if a > b => return Ok((i, Seek::Past)),
                    // A proper prefix of `key`, or smaller at byte `m`.
                    _ => {}
                }
            }
        }
        if lo < r {
            Ok((lo * RESTART_INTERVAL, Seek::of(self.restart_key(lo)?, key)))
        } else {
            Ok((self.n, Seek::Past))
        }
    }
}

/// How the key at a [`Table::seek`] position relates to the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seek {
    /// It equals the query.
    Equal,
    /// It starts with the query and is longer.
    Extends,
    /// There is no key there (the position is `len()`), or it does not start with the query.
    Past,
}

impl Seek {
    fn of(found: &[u8], query: &[u8]) -> Seek {
        if found == query {
            Seek::Equal
        } else if found.starts_with(query) {
            Seek::Extends
        } else {
            Seek::Past
        }
    }
}

/// Sequential reader over a table. A lending iterator: the yielded key borrows
/// the cursor's internal buffer, which avoids an allocation per entry.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    table: Table<'a>,
    index: usize,
    pos: usize,
    key: Vec<u8>,
}

impl<'a> Cursor<'a> {
    /// Index of the entry the next call to `next` returns.
    pub fn index(&self) -> usize {
        self.index
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(&[u8], Extent)>> {
        if self.index >= self.table.n {
            return Ok(None);
        }
        let extent = self.table.extent(self.index)?;
        Ok(self.next_key()?.map(|k| (k, extent)))
    }

    /// [`next`](Self::next) without decoding the extent.
    fn next_key(&mut self) -> Result<Option<&[u8]>> {
        if self.index >= self.table.n {
            return Ok(None);
        }
        let (shared, suffix, next) = decode_entry(self.table.keys, self.pos)?;
        if self.index % RESTART_INTERVAL == 0 && shared != 0 {
            return Err(Error::Corrupt("non-zero shared length at restart"));
        }
        if shared > self.key.len() {
            return Err(Error::Corrupt("shared length exceeds previous key"));
        }
        // Both are <= 4096, so the sum cannot overflow.
        check_key_len(shared + suffix.len())?;
        self.key.truncate(shared);
        self.key.extend_from_slice(suffix);
        self.index += 1;
        self.pos = next;
        Ok(Some(&self.key))
    }
}

/// Encodes a table. This is the only encoder of the format, so readers and
/// writers cannot drift apart.
#[derive(Debug, Clone, Default)]
pub struct TableBuilder {
    n: usize,
    extents: Vec<u8>,
    restarts: Vec<u8>,
    keys: Vec<u8>,
    first_key: Vec<u8>,
    last_key: Vec<u8>,
}

impl TableBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends an entry; keys must be non-empty, at most 4096 bytes and strictly increasing.
    pub fn push(&mut self, key: &[u8], extent: Extent) -> Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_LEN {
            return Err(Error::InvalidPath("key length must be 1..=4096"));
        }
        if self.n > 0 && key <= self.last_key.as_slice() {
            return Err(Error::InvalidPath("keys must be strictly increasing"));
        }
        let shared = if self.n % RESTART_INTERVAL == 0 {
            0
        } else {
            common_prefix_len(&self.last_key, key)
        };
        let suffix = &key[shared..];
        // Both header counts are u32; refuse before the encoding becomes unrepresentable.
        let added = 4 + suffix.len();
        if self.n >= u32::MAX as usize || self.keys.len().saturating_add(added) > u32::MAX as usize
        {
            return Err(Error::InvalidPath("table too large"));
        }
        if self.n % RESTART_INTERVAL == 0 {
            self.restarts
                .extend_from_slice(&(self.keys.len() as u32).to_le_bytes());
        }
        put_varint(&mut self.keys, shared);
        put_varint(&mut self.keys, suffix.len());
        self.keys.extend_from_slice(suffix);
        self.extents.extend_from_slice(&extent.encode());
        if self.n == 0 {
            self.first_key = key.to_vec();
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.n += 1;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn first_key(&self) -> Option<&[u8]> {
        (self.n > 0).then_some(self.first_key.as_slice())
    }

    /// Exact byte length `finish` will return.
    pub fn encoded_len(&self) -> usize {
        8 + self.extents.len() + self.restarts.len() + self.keys.len()
    }

    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        out.extend_from_slice(&(self.n as u32).to_le_bytes());
        out.extend_from_slice(&(self.keys.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.extents);
        out.extend_from_slice(&self.restarts);
        out.extend_from_slice(&self.keys);
        out
    }
}

fn put_varint(out: &mut Vec<u8>, v: usize) {
    // Callers pass values <= 4096, which always fit in two LEB128 bytes.
    debug_assert!(v <= MAX_VARINT);
    if v < 0x80 {
        out.push(v as u8);
    } else {
        out.push((v & 0x7f) as u8 | 0x80);
        out.push((v >> 7) as u8);
    }
}

/// Decodes a 1–2 byte LEB128 varint at `pos`, returning `(value, next_pos)`.
/// Non-minimal encodings are rejected so that every table has one encoding.
fn get_varint(buf: &[u8], pos: usize) -> Result<(usize, usize)> {
    let b0 = *buf.get(pos).ok_or(Error::Truncated)?;
    let next = pos.checked_add(1).ok_or(Error::Truncated)?;
    if b0 & 0x80 == 0 {
        return Ok((usize::from(b0), next));
    }
    let b1 = *buf.get(next).ok_or(Error::Truncated)?;
    if b1 & 0x80 != 0 {
        return Err(Error::Corrupt("varint longer than 2 bytes"));
    }
    if b1 == 0 {
        return Err(Error::Corrupt("non-minimal varint"));
    }
    let v = usize::from(b0 & 0x7f) | usize::from(b1) << 7;
    if v > MAX_VARINT {
        return Err(Error::Corrupt("varint value exceeds 4096"));
    }
    Ok((v, next.checked_add(1).ok_or(Error::Truncated)?))
}

/// Decodes one key-region entry: `(shared, suffix bytes, position after the entry)`.
fn decode_entry(keys: &[u8], pos: usize) -> Result<(usize, &[u8], usize)> {
    let (shared, pos) = get_varint(keys, pos)?;
    let (unshared, pos) = get_varint(keys, pos)?;
    let end = pos.checked_add(unshared).ok_or(Error::Truncated)?;
    let suffix = keys.get(pos..end).ok_or(Error::Truncated)?;
    Ok((shared, suffix, end))
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn check_key_len(len: usize) -> Result<()> {
    if (1..=MAX_KEY_LEN).contains(&len) {
        Ok(())
    } else {
        Err(Error::Corrupt("key length outside 1..=4096"))
    }
}

fn array<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn split(buf: &[u8], at: usize) -> Result<(&[u8], &[u8])> {
    if at > buf.len() {
        return Err(Error::Truncated);
    }
    Ok(buf.split_at(at))
}

fn to_usize(v: u64) -> Result<usize> {
    usize::try_from(v).map_err(|_| Error::Corrupt("value does not fit in usize"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn ext(i: u64) -> Extent {
        Extent {
            offset: 64 + i,
            length: i * 3,
            crc32c: i as u32 ^ 0xABCD,
        }
    }

    fn build(keys: &[Vec<u8>]) -> Vec<u8> {
        let mut b = TableBuilder::new();
        for (i, k) in keys.iter().enumerate() {
            b.push(k, ext(i as u64)).unwrap();
        }
        let len = b.encoded_len();
        let out = b.finish();
        assert_eq!(out.len(), len);
        out
    }

    fn keys_n(n: usize) -> Vec<Vec<u8>> {
        // Shared prefixes of varying length exercise the prefix compression.
        (0..n)
            .map(|i| format!("dir{:02}/file{:03}", i / 5, i).into_bytes())
            .collect()
    }

    /// Checks every lookup against a BTreeMap model, including probes between keys.
    fn check_model(keys: &[Vec<u8>]) {
        let bytes = build(keys);
        let t = Table::parse(&bytes).unwrap();
        t.validate().unwrap();
        assert_eq!(t.len(), keys.len());
        let model: BTreeMap<Vec<u8>, usize> = keys.iter().cloned().zip(0..).collect();
        let mut probes: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0xff; 5]];
        for k in keys {
            probes.push(k.clone());
            let mut lo = k.clone();
            lo.pop();
            probes.push(lo);
            let mut hi = k.clone();
            hi.push(0);
            probes.push(hi);
        }
        for p in &probes {
            let lb = model
                .range(p.clone()..)
                .next()
                .map_or(keys.len(), |(_, &i)| i);
            assert_eq!(t.lower_bound(p).unwrap(), lb, "lower_bound {p:?}");
            assert_eq!(t.get(p).unwrap(), model.get(p).map(|&i| ext(i as u64)));
            let fl = model.range(..=p.clone()).next_back().map(|(_, &i)| i);
            assert_eq!(t.floor(p).unwrap(), fl, "floor {p:?}");
            let rel = match keys.get(lb) {
                Some(k) if k == p => Seek::Equal,
                Some(k) if k.starts_with(p) => Seek::Extends,
                _ => Seek::Past,
            };
            assert_eq!(t.seek(p).unwrap(), (lb, rel), "seek {p:?}");
        }
        for start in 0..=keys.len() + 1 {
            let mut c = t.cursor(start).unwrap();
            let mut i = start;
            while let Some((k, e)) = c.next().unwrap() {
                assert_eq!(k, keys[i].as_slice());
                assert_eq!(e, ext(i as u64));
                i += 1;
            }
            assert_eq!(i, keys.len().max(start));
        }
    }

    #[test]
    fn empty_table() {
        let bytes = TableBuilder::new().finish();
        assert_eq!(bytes, [0u8; 8]);
        let t = Table::parse(&bytes).unwrap();
        t.validate().unwrap();
        assert!(t.is_empty());
        assert_eq!(t.lower_bound(b"a").unwrap(), 0);
        assert_eq!(t.get(b"a").unwrap(), None);
        assert_eq!(t.floor(b"a").unwrap(), None);
        assert!(t.cursor(0).unwrap().next().unwrap().is_none());
    }

    #[test]
    fn restart_boundaries() {
        for n in [1, 2, 15, 16, 17, 31, 32, 33, 100] {
            check_model(&keys_n(n));
        }
    }

    /// Keys that are prefixes of each other inside one restart run, where `seek` decides
    /// a key from its suffix alone.
    #[test]
    fn seek_within_runs_of_nested_prefixes() {
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for k in [
            "a", "ab", "abc", "abd", "abda", "ac", "b", "ba", "bab", "bb", "c",
        ] {
            keys.push(k.as_bytes().to_vec());
        }
        check_model(&keys);
        // The same keys spread over several runs.
        let mut many: Vec<Vec<u8>> = (0..40u8).map(|i| vec![b'0' + i / 10, i % 10]).collect();
        many.extend(keys.iter().cloned());
        many.sort();
        check_model(&many);
        let bytes = build(&keys);
        let t = Table::parse(&bytes).unwrap();
        assert_eq!(t.seek(b"ab").unwrap(), (1, Seek::Equal));
        assert_eq!(t.seek(b"abd").unwrap(), (3, Seek::Equal));
        assert_eq!(t.seek(b"abb").unwrap(), (2, Seek::Past));
        assert_eq!(t.seek(b"ba").unwrap(), (7, Seek::Equal));
        assert_eq!(t.seek(b"aba").unwrap(), (2, Seek::Past));
        assert_eq!(t.seek(b"bb").unwrap(), (9, Seek::Equal));
        assert_eq!(t.seek(b"").unwrap(), (0, Seek::Extends));
        assert_eq!(t.seek(b"d").unwrap(), (11, Seek::Past));
    }

    #[test]
    fn long_keys_use_two_byte_varints() {
        let keys: Vec<Vec<u8>> = (0..40u8)
            .map(|i| {
                let mut k = vec![b'x'; 4000];
                k.push(b'a' + i / 26);
                k.push(b'a' + i % 26);
                k
            })
            .collect();
        check_model(&keys);
        check_model(&[vec![b'z'; 4096]]);
    }

    #[test]
    fn builder_rejects_bad_keys() {
        let mut b = TableBuilder::new();
        assert!(b.push(b"", ext(0)).is_err());
        assert!(b.push(&[b'a'; 4097], ext(0)).is_err());
        b.push(b"b", ext(0)).unwrap();
        assert!(b.push(b"b", ext(0)).is_err());
        assert!(b.push(b"a", ext(0)).is_err());
        b.push(b"c", ext(0)).unwrap();
        assert_eq!(b.first_key(), Some(&b"b"[..]));
        assert_eq!(b.len(), 2);
        assert_eq!(TableBuilder::new().first_key(), None);
    }

    #[test]
    fn varint_edges() {
        assert_eq!(get_varint(&[0x00], 0), Ok((0, 1)));
        assert_eq!(get_varint(&[0x7f], 0), Ok((127, 1)));
        assert_eq!(get_varint(&[0x80, 0x01], 0), Ok((128, 2)));
        assert_eq!(get_varint(&[0x80, 0x20], 0), Ok((4096, 2)));
        assert!(matches!(
            get_varint(&[0x81, 0x20], 0),
            Err(Error::Corrupt(_))
        )); // 4097
        assert!(matches!(
            get_varint(&[0xff, 0x7f], 0),
            Err(Error::Corrupt(_))
        )); // 16383
        assert!(matches!(
            get_varint(&[0x80, 0x80, 0x01], 0),
            Err(Error::Corrupt(_))
        )); // 3 bytes
        assert!(matches!(
            get_varint(&[0x80, 0x00], 0),
            Err(Error::Corrupt(_))
        )); // non-minimal
        assert_eq!(get_varint(&[0x80], 0), Err(Error::Truncated));
        assert_eq!(get_varint(&[], 0), Err(Error::Truncated));
        let mut v = Vec::new();
        for x in [0, 1, 127, 128, 129, 4095, 4096] {
            v.clear();
            put_varint(&mut v, x);
            assert_eq!(get_varint(&v, 0), Ok((x, v.len())));
        }
    }

    /// Builds a one-entry table whose key region is `keys` verbatim.
    fn raw_one(keys: &[u8]) -> Vec<u8> {
        let mut t = vec![1, 0, 0, 0];
        t.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        t.extend_from_slice(&[0; 20]);
        t.extend_from_slice(&[0; 4]);
        t.extend_from_slice(keys);
        t
    }

    #[test]
    fn rejects_bad_key_regions() {
        let cases: &[&[u8]] = &[
            &[0x80, 0x80, 0x01, 0x01, b'a'], // 3-byte varint
            &[0x00, 0x81, 0x20],             // unshared 4097
            &[0x01, 0x01, b'a'],             // shared != 0 at restart
            &[0x00, 0x00],                   // empty key
            &[0x00, 0x05, b'a'],             // suffix runs past region
            &[0x00, 0x01, b'a', 0x00],       // trailing bytes
        ];
        for keys in cases {
            let bytes = raw_one(keys);
            let t = Table::parse(&bytes).unwrap();
            assert!(t.validate().is_err(), "{keys:?}");
        }
        // Restart table pointing to the wrong position.
        let mut bytes = raw_one(&[0x00, 0x01, b'a']);
        bytes[28] = 1;
        assert!(Table::parse(&bytes).unwrap().validate().is_err());
        // Empty table with a non-empty key region.
        let bytes = [0, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(Table::parse(&bytes).unwrap().validate().is_err());
    }

    /// A key longer than 4096 bytes cannot be written in one entry (the varint stops at
    /// 4096) but can be assembled from a shared prefix: every read path refuses it.
    #[test]
    fn rejects_keys_over_4096_from_shared_prefix() {
        let mut keys = vec![0, 0x80, 0x20]; // shared 0, unshared 4096
        keys.extend_from_slice(&[b'k'; 4096]);
        keys.extend_from_slice(&[0x80, 0x20, 0x01, b'x']); // shared 4096 + 1 = 4097
        let mut t = vec![2, 0, 0, 0];
        t.extend_from_slice(&(keys.len() as u32).to_le_bytes());
        t.extend_from_slice(&[0; 40]);
        t.extend_from_slice(&[0; 4]);
        t.extend_from_slice(&keys);
        let table = Table::parse(&t).unwrap();
        assert!(matches!(table.validate(), Err(Error::Corrupt(_))));
        let mut c = table.cursor(0).unwrap();
        assert!(c.next().unwrap().is_some());
        assert!(c.next().is_err());
        assert!(table.cursor(1).unwrap().next().is_err());
        let _ = table.lower_bound(&[b'k'; 4097]);
        let _ = table.get(b"k");
    }

    /// Found by `fuzz/fuzz_targets/table.rs`: restart[0] = 1 skipped a junk byte before
    /// the first key, and `validate` accepted it, so the encoding was not canonical.
    #[test]
    fn rejects_bytes_before_first_key() {
        #[rustfmt::skip]
        let bytes: &[u8] = &[
            0x01, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x5f, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x40, 0x00, 0xd1, 0x7a, 0x44, 0xbe, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x02, 0xfa, 0x70,
        ];
        let t = Table::parse(bytes).unwrap();
        assert!(matches!(t.validate(), Err(Error::Corrupt(_))));
    }

    #[test]
    fn rejects_unsorted_and_bad_shared() {
        // "b" then "a": not increasing.
        let mut b = TableBuilder::new();
        b.push(b"a", ext(0)).unwrap();
        b.push(b"b", ext(1)).unwrap();
        let mut bytes = b.finish();
        let k = bytes.len() - 6; // key region: 00 01 'a' 00 01 'b'
        bytes.swap(k + 2, k + 5);
        assert!(Table::parse(&bytes).unwrap().validate().is_err());
        // shared larger than the previous key.
        let mut bytes = build(&[b"a".to_vec(), b"ab".to_vec()]);
        let k = bytes.len() - 6; // 00 01 'a' | 01 01 'b'
        bytes[k + 3] = 2;
        assert!(Table::parse(&bytes).unwrap().validate().is_err());
    }

    #[test]
    fn rejects_non_longest_shared() {
        // "ab" then "ac" encoded with shared 0 instead of 1: same keys, different bytes.
        let keys = [0, 2, b'a', b'b', 0, 2, b'a', b'c'];
        let mut t = vec![2, 0, 0, 0, keys.len() as u8, 0, 0, 0];
        t.extend_from_slice(&[0; 40]); // two extents
        t.extend_from_slice(&[0; 4]); // restart[0] = 0
        t.extend_from_slice(&keys);
        let table = Table::parse(&t).unwrap();
        assert!(matches!(table.validate(), Err(Error::Corrupt(_))));
        // The canonical encoding of the same keys passes.
        let ok = build(&[b"ab".to_vec(), b"ac".to_vec()]);
        Table::parse(&ok).unwrap().validate().unwrap();
        // Shared 0 is still required (and fine) at a restart point even with a common prefix.
        check_model(&keys_n(17));
    }

    #[test]
    fn parse_length_equation() {
        let bytes = build(&keys_n(17));
        assert!(Table::parse(&bytes).is_ok());
        assert_eq!(
            Table::parse(&bytes[..bytes.len() - 1]).unwrap_err(),
            Error::Truncated
        );
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(Table::parse(&longer), Err(Error::Corrupt(_))));
        assert_eq!(Table::parse(&[0; 7]).unwrap_err(), Error::Truncated);
        // Huge counts must not overflow or allocate.
        assert_eq!(Table::parse(&[0xff; 8]).unwrap_err(), Error::Truncated);
    }

    /// Pins the byte format of spec §4 independently of the encoder.
    #[test]
    fn golden() {
        let mut b = TableBuilder::new();
        b.push(
            b"a/b",
            Extent {
                offset: 64,
                length: 5,
                crc32c: 0x0403_0201,
            },
        )
        .unwrap();
        b.push(
            b"a/c",
            Extent {
                offset: 69,
                length: 0,
                crc32c: 0,
            },
        )
        .unwrap();
        b.push(
            b"b",
            Extent {
                offset: 0x1_0000_0000,
                length: 256,
                crc32c: 0xFFFF_FFFF,
            },
        )
        .unwrap();
        #[rustfmt::skip]
        let expected: &[u8] = &[
            3, 0, 0, 0,                         // entry_count = 3
            11, 0, 0, 0,                        // keys_length = 5 + 3 + 3
            64, 0, 0, 0, 0, 0, 0, 0,  5, 0, 0, 0, 0, 0, 0, 0,  1, 2, 3, 4,
            69, 0, 0, 0, 0, 0, 0, 0,  0, 0, 0, 0, 0, 0, 0, 0,  0, 0, 0, 0,
            0, 0, 0, 0, 1, 0, 0, 0,   0, 1, 0, 0, 0, 0, 0, 0,  0xff, 0xff, 0xff, 0xff,
            0, 0, 0, 0,                         // restart[0] = 0
            0, 3, b'a', b'/', b'b',             // "a/b"
            2, 1, b'c',                         // "a/" + "c"
            0, 1, b'b',                         // shared 0: "b"
        ];
        assert_eq!(b.finish(), expected);

        // 17 entries: second restart, forced shared=0 at entry 16, and a 2-byte varint.
        let long = vec![b'k'; 200];
        let mut b = TableBuilder::new();
        let mut keys: Vec<Vec<u8>> = (0..16u8).map(|i| vec![b'a', b'a' + i]).collect();
        keys.push(vec![b'b']);
        let mut last = vec![b'b'];
        last.extend_from_slice(&long);
        keys.push(last);
        for k in &keys {
            b.push(k, Extent::default()).unwrap();
        }
        let mut expected = Vec::new();
        expected.extend_from_slice(&18u32.to_le_bytes());
        // keys: 4 + 15*3 + 3 + (1 + 2 + 200) = 255
        expected.extend_from_slice(&255u32.to_le_bytes());
        expected.extend_from_slice(&[0; 20 * 18]);
        expected.extend_from_slice(&0u32.to_le_bytes());
        expected.extend_from_slice(&49u32.to_le_bytes());
        expected.extend_from_slice(&[0, 2, b'a', b'a']);
        for i in 1..16u8 {
            expected.extend_from_slice(&[1, 1, b'a' + i]);
        }
        expected.extend_from_slice(&[0, 1, b'b']);
        expected.extend_from_slice(&[1, 0xC8, 0x01]); // shared 1, unshared 200 = 0x48|0x80, 0x01
        expected.extend_from_slice(&long);
        assert_eq!(b.finish(), expected);
    }
}
