use crate::{Error, Extent, Result, Table};
use std::ops::ControlFlow;

/// Sans-I/O enumeration of the keys that start with `prefix`, across consecutive index
/// blocks (spec §5).
///
/// Drive it with `while let Some(b) = scan.next_block() { scan.feed(&fetch(b)?, ..)?; }`.
/// Every feed either ends the scan or moves to the next block index, so a scan takes
/// at most `root.len()` feeds whatever the blocks contain.
#[derive(Debug, Clone)]
pub struct PrefixScan {
    prefix: Vec<u8>,
    /// Lower bound for the first fed block; later blocks are read from their start.
    start: Option<Vec<u8>>,
    next: Option<usize>,
    blocks: usize,
}

impl PrefixScan {
    /// `resume`, if given, is the first key to consider (a listing continued after
    /// key `k` passes `k + [0]`); it must not sort before `prefix`.
    pub fn new(root: &Table, prefix: &[u8], resume: Option<&[u8]>) -> Result<PrefixScan> {
        let start = resume.unwrap_or(prefix);
        if start < prefix {
            return Err(Error::InvalidPath("resume key sorts before the prefix"));
        }
        // A start above the prefix that does not extend it sorts after every key that does.
        let next = if root.is_empty() || !start.starts_with(prefix) {
            None
        } else {
            Some(root.floor(start)?.unwrap_or(0))
        };
        Ok(PrefixScan {
            prefix: prefix.to_vec(),
            start: Some(start.to_vec()),
            next,
            blocks: root.len(),
        })
    }

    /// Root-entry index of the block `feed` needs next; `None` once the scan is over.
    pub fn next_block(&self) -> Option<usize> {
        self.next
    }

    /// Consumes the block named by `next_block` (already CRC-checked by the caller) and
    /// calls `emit(key without the prefix, extent)` for its matching keys in order.
    /// `emit` returning `Break` ends the scan and is passed through.
    pub fn feed<B>(
        &mut self,
        block: &Table,
        mut emit: impl FnMut(&[u8], Extent) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        let Some(current) = self.next.take() else {
            return Ok(ControlFlow::Continue(()));
        };
        let first = match self.start.take() {
            Some(s) => block.lower_bound(&s)?,
            None => 0,
        };
        let mut cursor = block.cursor(first)?;
        while let Some((key, extent)) = cursor.next()? {
            let Some(rest) = key.strip_prefix(self.prefix.as_slice()) else {
                return Ok(ControlFlow::Continue(())); // first key past the prefix: done
            };
            if let ControlFlow::Break(b) = emit(rest, extent) {
                return Ok(ControlFlow::Break(b));
            }
        }
        // Block exhausted: the keys may continue in the next one.
        self.next = current.checked_add(1).filter(|&n| n < self.blocks);
        Ok(ControlFlow::Continue(()))
    }
}

/// The index block that holds the entry searched for with `q` (from
/// [`query_key`](crate::query_key)), if any block can (spec §5, §6.4).
///
/// In a case-insensitive archive the wanted key only starts with `q`, so it can be the
/// first key of the block after the one `q` itself falls into; the root key tells.
pub fn find_block(root: &Table, q: &[u8], case_insensitive: bool) -> Result<Option<usize>> {
    if !case_insensitive {
        return root.floor(q);
    }
    let i = root.lower_bound(q)?;
    if let Some((k, _)) = root.cursor(i)?.next()? {
        if k.starts_with(q) {
            return Ok(Some(i));
        }
    }
    Ok(i.checked_sub(1))
}

/// Searches the block chosen by [`find_block`] for `q`: an exact match, or in a
/// case-insensitive archive the one key that starts with `q`. Returns its index in
/// the block and its extent.
pub fn find_in_block(
    block: &Table,
    q: &[u8],
    case_insensitive: bool,
) -> Result<Option<(usize, Extent)>> {
    let i = block.lower_bound(q)?;
    let hit = match block.cursor(i)?.next()? {
        Some((k, e)) if k == q || (case_insensitive && k.starts_with(q)) => Some((i, e)),
        _ => None,
    };
    Ok(hit)
}
