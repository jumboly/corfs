//! Whether an NTFS volume was detached cleanly, from its log (`$LogFile`).
//!
//! NTFS writes metadata to the log first. After a crash (or in an image copied while
//! attached) file records and indexes may be older than the log, which the next mount
//! replays; this tool does not, and could pack old or half-changed directories without
//! noticing. So a log that does not say "clean" is refused, and so is one that cannot be
//! judged.
//!
//! The log starts with two copies of a restart page, written in turn: at offset 0 and at
//! the system page size. The one with the higher LSN is current. NTFS is done with the log
//! when no client has it open (Windows 2000) or when the restart area carries the "volume
//! is clean" flag, set when dismounting and cleared when mounting (Windows XP and later).
//! Offsets, all little-endian. Page: 0x00 signature `RSTR`, 0x04/0x06 update sequence offset
//! and count, 0x10 system page size, 0x18 restart area offset, 0x1A/0x1C minor/major
//! version. Restart area: 0x00 current LSN, 0x08 clients, 0x0C first client in use, 0x0E flags.

use std::io;

const NO_CLIENT: u16 = 0xFFFF;
const VOLUME_IS_CLEAN: u16 = 0x0002;
const SECTOR: usize = 512;
/// Bytes read at a time when checking that the log is empty.
const CHUNK: u64 = 1 << 20;

struct RestartPage {
    page_size: u64,
    lsn: u64,
    clean: bool,
    version: (u16, u16),
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Why the log of `len` bytes, read with `read(offset, length)`, does not show a cleanly
/// detached volume; `None` when it does.
pub fn problem(
    len: u64,
    read: &mut dyn FnMut(u64, u64) -> io::Result<Vec<u8>>,
) -> io::Result<Option<&'static str>> {
    const DAMAGED: Option<&str> = Some("its log ($LogFile) is damaged or of an unknown kind");
    if len < 2 * SECTOR as u64 {
        return Ok(DAMAGED);
    }
    if read(0, 4)? == [0xFF; 4] {
        // An emptied log, which has nothing to replay: how mkntfs makes it, and ntfs-3g
        // leaves it. Anything in it after an empty start is not that.
        let mut at = 0;
        while at < len {
            let n = CHUNK.min(len - at);
            if read(at, n)?.iter().any(|&b| b != 0xFF) {
                return Ok(DAMAGED);
            }
            at += n;
        }
        return Ok(None);
    }
    // Both copies must be readable. A torn one is what a power cut leaves; the other alone
    // would not show that something newer was being written.
    let Some(first) = restart_page(0, len, read)? else {
        return Ok(DAMAGED);
    };
    let Some(second) = restart_page(first.page_size, len, read)? else {
        return Ok(DAMAGED);
    };
    let newest = first.lsn.max(second.lsn);
    for page in [&first, &second] {
        if page.lsn != newest {
            continue;
        }
        if !page.clean {
            return Ok(Some("its log ($LogFile) is still open"));
        }
        // Windows 8 and later use version 2.0 while mounted and go back to 1.1 when
        // dismounting; 2.0 left behind means that metadata may have stayed in a cache
        // (fast startup, hibernation).
        if page.version != (1, 1) {
            return Ok(Some(
                "its log ($LogFile) is in the version of a mounted volume",
            ));
        }
    }
    Ok(None)
}

/// The restart page at `at`, or `None` when there is no intact one of a known version.
fn restart_page(
    at: u64,
    len: u64,
    read: &mut dyn FnMut(u64, u64) -> io::Result<Vec<u8>>,
) -> io::Result<Option<RestartPage>> {
    if at.checked_add(SECTOR as u64).is_none_or(|end| end > len) {
        return Ok(None);
    }
    let head = read(at, SECTOR as u64)?;
    let Some(page_size) = le32(&head, 0x10).map(u64::from) else {
        return Ok(None);
    };
    if !(512..=65536).contains(&page_size)
        || !page_size.is_power_of_two()
        || (at != 0 && at != page_size)
        || at + page_size > len
    {
        return Ok(None);
    }
    Ok(parse(&read(at, page_size)?))
}

fn parse(page: &[u8]) -> Option<RestartPage> {
    // `CHKD` (rewritten by chkdsk and not mounted since) is not accepted: rare, and
    // mounting the volume once replaces it.
    if page.get(..4)? != b"RSTR" {
        return None;
    }
    // The update sequence: the last two bytes of every sector hold the same number, or
    // the page was only partly written.
    let usa = usize::from(le16(page, 0x04)?);
    let usa_end = usa + 2 * (page.len() / SECTOR + 1);
    if usize::from(le16(page, 0x06)?) != page.len() / SECTOR + 1
        || usa < 0x1E
        || usa_end > SECTOR - 2
    {
        return None;
    }
    let number = le16(page, usa)?;
    let (sectors, _) = page.as_chunks::<SECTOR>();
    if !sectors.iter().all(|s| le16(s, SECTOR - 2) == Some(number)) {
        return None;
    }
    let version = (le16(page, 0x1C)?, le16(page, 0x1A)?);
    if version != (1, 1) && version != (2, 0) {
        return None;
    }
    // Before the first sector's end, so none of the fields is one the update sequence
    // replaced.
    let area = usize::from(le16(page, 0x18)?);
    if area % 8 != 0 || area < usa_end || area + 0x10 > SECTOR - 2 {
        return None;
    }
    let clients = le16(page, area + 0x08)?;
    let in_use = le16(page, area + 0x0C)?;
    if in_use != NO_CLIENT && in_use >= clients {
        return None;
    }
    let flags = le16(page, area + 0x0E)?;
    Some(RestartPage {
        page_size: page.len() as u64,
        lsn: le64(page, area)?,
        clean: in_use == NO_CLIENT || flags & VOLUME_IS_CLEAN != 0,
        version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 4096;

    /// A restart page as Windows XP and later write it.
    fn page(lsn: u64, in_use: u16, flags: u16, version: (u16, u16)) -> Vec<u8> {
        let mut p = vec![0u8; PAGE];
        let mut put = |at: usize, b: &[u8]| p[at..at + b.len()].copy_from_slice(b);
        put(0x00, b"RSTR");
        put(0x04, &0x1Eu16.to_le_bytes());
        put(0x06, &9u16.to_le_bytes());
        put(0x10, &(PAGE as u32).to_le_bytes());
        put(0x14, &(PAGE as u32).to_le_bytes());
        put(0x18, &0x30u16.to_le_bytes());
        put(0x1A, &version.1.to_le_bytes());
        put(0x1C, &version.0.to_le_bytes());
        put(0x1E, &7u16.to_le_bytes());
        put(0x30, &lsn.to_le_bytes());
        put(0x38, &1u16.to_le_bytes());
        put(0x3A, &NO_CLIENT.to_le_bytes());
        put(0x3C, &in_use.to_le_bytes());
        put(0x3E, &flags.to_le_bytes());
        for s in 0..PAGE / SECTOR {
            put(s * SECTOR + SECTOR - 2, &7u16.to_le_bytes());
        }
        p
    }

    fn log(first: Vec<u8>, second: Vec<u8>) -> Vec<u8> {
        let mut l = first;
        l.extend(second);
        l.resize(64 * 1024, 0xFF);
        l
    }

    fn check(log: &[u8]) -> Option<&'static str> {
        problem(log.len() as u64, &mut |at, n| {
            Ok(log[at as usize..(at + n) as usize].to_vec())
        })
        .unwrap()
    }

    const V1: (u16, u16) = (1, 1);

    #[test]
    fn the_newer_restart_page_decides() {
        let clean = |lsn| page(lsn, 0, VOLUME_IS_CLEAN, V1);
        let open = |lsn| page(lsn, 0, 0, V1);
        assert_eq!(check(&log(clean(5), clean(4))), None);
        assert_eq!(check(&log(open(4), clean(5))), None);
        assert_eq!(check(&log(clean(5), open(4))), None);
        assert!(check(&log(open(5), clean(4))).is_some());
        assert!(check(&log(clean(4), open(5))).is_some());
        // As new as each other: both have to be clean.
        assert!(check(&log(clean(5), open(5))).is_some());
        assert!(check(&log(open(5), clean(5))).is_some());
        // No client: closed, whatever the flags (Windows 2000).
        let closed = |lsn| page(lsn, NO_CLIENT, 0, V1);
        assert_eq!(check(&log(closed(5), closed(4))), None);
    }

    #[test]
    fn a_log_in_the_version_of_a_mounted_volume_is_not_clean() {
        let v2 = |lsn| page(lsn, 0, VOLUME_IS_CLEAN, (2, 0));
        let v1 = |lsn| page(lsn, 0, VOLUME_IS_CLEAN, V1);
        assert!(check(&log(v2(5), v1(4))).is_some());
        assert_eq!(check(&log(v2(4), v1(5))), None);
        assert!(check(&log(page(5, 0, VOLUME_IS_CLEAN, (3, 0)), v1(6))).is_some());
    }

    #[test]
    fn only_a_wholly_empty_log_is_empty() {
        let mut l = vec![0xFF; 3 << 20];
        assert_eq!(check(&l), None);
        let last = l.len() - 1;
        l[last] = 0;
        assert!(check(&l).is_some());
        assert!(check(&[0; 64 * 1024]).is_some());
        assert!(check(&[]).is_some());
    }

    #[test]
    fn what_cannot_be_judged_is_not_clean() {
        let clean = |lsn| page(lsn, 0, VOLUME_IS_CLEAN, V1);
        let good = log(clean(5), clean(4));
        assert_eq!(check(&good), None);
        // Torn (in either copy), another signature, bad geometry, a client that does not
        // exist, a missing second copy.
        for (at, b) in [
            (3 * SECTOR - 1, 9),
            (PAGE + 3 * SECTOR - 1, 9),
            (0, b'C'),
            (0x04, 0xFF),
            (0x06, 8),
            (0x11, 0x11),
            (0x18, 0x31),
            (0x19, 0x02),
            (0x3C, 1),
        ] {
            let mut bad = good.clone();
            bad[at] = b;
            assert!(check(&bad).is_some(), "{at:#x}");
        }
        assert!(check(&log(clean(5), vec![0xFF; PAGE])).is_some());
        assert!(check(&good[..PAGE]).is_some());
        assert!(check(&good[..PAGE + 100]).is_some());
    }
}
