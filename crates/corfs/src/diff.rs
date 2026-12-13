//! Comparing two archives by their indexes (`corfs diff`).

use crate::{Archive, Entries, Entry, Error, Result, Stat};
use corfs_core::{Kind, NAME_END, entry_key_into};
use std::cmp::Ordering;
use std::ops::ControlFlow;

/// One difference between two archives, as reported by [`diff`].
///
/// A path that is a file on one side and a directory on the other is two changes, a
/// [`Removed`](Change::Removed) and an [`Added`](Change::Added): they are different
/// entries (spec §6.2) and come out at their own places in the merge order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change<'a> {
    /// Only in `new`.
    Added { path: &'a str, stat: Stat },
    /// Only in `old`.
    Removed { path: &'a str, stat: Stat },
    /// A file in both whose contents differ (see [`diff`] for what "differ" means).
    /// `path` is spelled as in `new`.
    Modified {
        path: &'a str,
        old_len: u64,
        new_len: u64,
    },
    /// Case-insensitive archives only: the same entry (equal ignoring ASCII case) whose
    /// own name is spelled differently, e.g. `Roads.shp` → `roads.shp`. Reported once,
    /// for the entry whose name changed: the format stores each spelling only in its
    /// own entry (spec §6.4), so the children of a respelled directory are not
    /// respelled themselves. A respelled file whose contents also differ is reported
    /// as `Respelled` followed by `Modified`. `stat` is the entry's in `new`.
    Respelled {
        old: &'a str,
        new: &'a str,
        stat: Stat,
    },
}

/// Streams the differences from `old` to `new` to `f` in a deterministic order (the
/// archives' common key order, spec §6.2/§6.4); `f` returning `Break` stops early.
///
/// Both indexes are scanned once, side by side; memory does not grow with the number
/// of entries. Directories take part: an added or removed directory (empty or not) is
/// a change of its own, besides the changes of its contents. Only contents count, not
/// layout: block size, dedup and data placement make no difference.
///
/// **What "equal" means.** With `exact == false` two files are equal when their
/// lengths and their stored CRC-32C values are equal, and **no file data is read**.
/// This is not a proof of equality: different contents of equal length share a CRC-32C
/// with probability about 2⁻³² per pair, and collisions can also be made on purpose.
/// It is the cheap mode. With `exact == true`, files whose length and CRC match are
/// additionally compared byte by byte (this reads both files); files whose length or
/// CRC differ are reported as modified without reading data. Neither mode checks a
/// stored CRC against the data; that is `verify`'s job.
///
/// Both archives must be local ([`Error::Unsupported`] otherwise: the scan reads every
/// index block) and in the same case mode, otherwise there is no common order to
/// merge by and an [`Error::InvalidInput`] is returned. Corruption found in either
/// index while scanning is returned as an error; changes already passed to `f` stand.
pub fn diff<B>(
    old: &Archive,
    new: &Archive,
    exact: bool,
    mut f: impl FnMut(Change<'_>) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    let (old_entries, new_entries) = (old.entries()?, new.entries()?);
    let ci = old.header().case_insensitive;
    if ci != new.header().case_insensitive {
        return Err(Error::InvalidInput(
            "cannot compare an archive packed with --ignore-case with one packed without it: \
             their entries are in different orders and match differently"
                .into(),
        ));
    }
    let mut a = Side::new(old_entries, ci);
    let mut b = Side::new(new_entries, ci);
    a.advance()?;
    b.advance()?;
    loop {
        // A finished side sorts after everything, so the other one drains.
        let ord = match (&a.cur, &b.cur) {
            (None, None) => return Ok(ControlFlow::Continue(())),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), Some(_)) => a.key.cmp(&b.key),
        };
        let flow = match ord {
            Ordering::Less => f(Change::Removed {
                path: &a.path,
                stat: a.stat(),
            }),
            Ordering::Greater => f(Change::Added {
                path: &b.path,
                stat: b.stat(),
            }),
            Ordering::Equal => same_key(&a, &b, exact, &mut f),
        };
        if let ControlFlow::Break(v) = flow {
            return Ok(ControlFlow::Break(v));
        }
        if ord != Ordering::Greater {
            a.advance()?;
        }
        if ord != Ordering::Less {
            b.advance()?;
        }
    }
}

/// The changes between two entries with the same key (so the same kind).
fn same_key<B>(
    a: &Side<'_>,
    b: &Side<'_>,
    exact: bool,
    f: &mut impl FnMut(Change<'_>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    // Equal keys mean equal folded paths, so only the entry's own name can be spelled
    // differently; its parents' spellings belong to their own entries.
    if name(&a.path) != name(&b.path) {
        f(Change::Respelled {
            old: &a.path,
            new: &b.path,
            stat: b.stat(),
        })?;
    }
    let (Some(Some(x)), Some(Some(y))) = (a.cur, b.cur) else {
        return ControlFlow::Continue(());
    };
    let differ = x.1.length != y.1.length
        || x.1.crc32c != y.1.crc32c
        // Only reached when length and CRC match: the one case the cheap mode guesses.
        || (exact && x.0 != y.0);
    if differ {
        f(Change::Modified {
            path: &b.path,
            old_len: x.1.length,
            new_len: y.1.length,
        })?;
    }
    ControlFlow::Continue(())
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// One archive's scan with its current entry copied out, so that the two scans can
/// advance independently of each other.
struct Side<'a> {
    entries: Entries<'a>,
    ci: bool,
    /// `None` when the scan is over; else `Some(None)` for a directory, or the file's
    /// data (a slice of the mapping, not read unless compared) and extent.
    cur: Option<Option<(&'a [u8], corfs_core::Extent)>>,
    path: String,
    /// The current entry's key, up to and including `0xFE` in a case-insensitive
    /// archive: what the merge compares (see `advance`).
    key: Vec<u8>,
}

impl<'a> Side<'a> {
    fn new(entries: Entries<'a>, ci: bool) -> Self {
        Side {
            entries,
            ci,
            cur: None,
            path: String::new(),
            key: Vec::new(),
        }
    }

    fn stat(&self) -> Stat {
        match self.cur {
            Some(Some((_, e))) => Stat::File(e),
            _ => Stat::Dir,
        }
    }

    fn advance(&mut self) -> Result<()> {
        let (kind, path, cur) = match self.entries.next()? {
            None => {
                self.cur = None;
                return Ok(());
            }
            Some(Entry::File { path, data, extent }) => (Kind::File, path, Some((data, extent))),
            Some(Entry::Dir { path }) => (Kind::Dir, path, None),
        };
        // Merging by the yielded paths would be wrong: entries come in key order, where
        // a directory's files precede its subtrees (`a.txt` before `a/z`) and, ignoring
        // case, a name follows the longer names it begins (`ab` before `a`). So the
        // key is rebuilt from the path, as the writer built it.
        entry_key_into(kind, path.as_bytes(), self.ci, &mut self.key);
        if self.ci {
            // The rest is the original spelling, which must not affect matching.
            // Cutting there keeps the order: 0xFE occurs once per key, at the end of
            // the folded name, so neither of two different cut keys is a prefix of
            // the other and they compare as the full keys do.
            let end = self.key.iter().position(|&b| b == NAME_END);
            self.key.truncate(end.map_or(self.key.len(), |i| i + 1));
        }
        self.path.clear();
        self.path.push_str(path);
        self.cur = Some(cur);
        Ok(())
    }
}
