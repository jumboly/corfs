use crate::{validate_path, Error, Extent, Result, Table};

/// Sans-I/O listing of the immediate children of one directory across index blocks.
///
/// Drive it with `while let Some(b) = walk.next_block() { walk.feed(&root, &fetch(b)?, ..)? }`.
/// Children are emitted exactly once each, in archive key order: a file sorts as
/// its name and a subdirectory as `name + "/"`. Subtrees are skipped by seeking,
/// so a large subdirectory costs at most one extra block fetch rather than a scan.
#[derive(Debug, Clone)]
pub struct DirWalk {
    prefix: Vec<u8>,
    /// Lower bound for the next key to examine; always `>= prefix`.
    seek: Vec<u8>,
    next: Option<usize>,
}

impl DirWalk {
    /// `dir` is `""` for the root, otherwise a valid path without a trailing `/`.
    /// A missing directory or a file simply lists nothing.
    pub fn new(root: &Table, dir: &[u8]) -> Result<DirWalk> {
        let mut prefix = Vec::new();
        if !dir.is_empty() {
            validate_path(dir)?;
            prefix.extend_from_slice(dir);
            prefix.push(b'/');
        }
        let next = if root.is_empty() {
            None
        } else {
            Some(root.floor(&prefix)?.unwrap_or(0))
        };
        Ok(DirWalk {
            seek: prefix.clone(),
            prefix,
            next,
        })
    }

    /// Root-entry index of the block `feed` needs next; `None` once the listing is complete.
    pub fn next_block(&self) -> Option<usize> {
        self.next
    }

    /// Consumes the block named by `next_block` (already CRC-checked by the caller).
    pub fn feed(
        &mut self,
        root: &Table,
        block: &Table,
        mut emit: impl FnMut(&str, Option<Extent>),
    ) -> Result<()> {
        let Some(current) = self.next.take() else {
            return Ok(());
        };
        let mut i = block.lower_bound(&self.seek)?;
        let mut cursor = block.cursor(i)?;
        loop {
            let Some((key, extent)) = cursor.next()? else {
                // Ran off this block. Normally the walk continues in the next block, but
                // after a subtree skip the target may be further; `max` keeps progress
                // strictly forward even on corrupt roots.
                let after = current
                    .checked_add(1)
                    .ok_or(Error::Corrupt("block index overflow"))?;
                let target = root.floor(&self.seek)?.unwrap_or(0).max(after);
                self.next = (target < root.len()).then_some(target);
                return Ok(());
            };
            let Some(rest) = key.strip_prefix(self.prefix.as_slice()) else {
                return Ok(()); // first key outside the directory: done
            };
            let (name, is_dir) = match rest.iter().position(|&b| b == b'/') {
                Some(j) => (rest.get(..j).unwrap_or_default(), true),
                None => (rest, false),
            };
            if name.is_empty() {
                return Err(Error::Corrupt("empty path component"));
            }
            let name_str =
                std::str::from_utf8(name).map_err(|_| Error::Corrupt("path is not UTF-8"))?;
            if !is_dir {
                emit(name_str, Some(extent));
                i += 1;
                continue;
            }
            emit(name_str, None);
            // '0' is '/' + 1, so `prefix + name + "0"` is the first key past the subtree.
            self.seek.clear();
            self.seek.extend_from_slice(&self.prefix);
            self.seek.extend_from_slice(name);
            self.seek.push(b'0');
            let skip_to = block.lower_bound(&self.seek)?;
            // Guarantees forward progress if a corrupt block is not actually sorted.
            if skip_to <= i {
                return Err(Error::Corrupt("keys not sorted"));
            }
            i = skip_to;
            cursor = block.cursor(i)?;
        }
    }
}
