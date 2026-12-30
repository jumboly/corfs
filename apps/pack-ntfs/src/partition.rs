//! Finding the NTFS volume on a disk: the device itself when it starts with an NTFS
//! boot sector (an image of a volume), otherwise the one primary MBR or GPT partition that does.
//! A disk with an extended MBR partition is refused, since the logical partitions inside it
//! (one of which could be another NTFS volume) are not looked at. Partition
//! tables count in the disk's logical sectors ([`Device::sector_size`]: 512 bytes, or
//! 4096 on a 4Kn VHDX).

use crate::device::{Device, invalid};
use std::io;

/// Bytes of a boot sector and of an MBR, whatever the sector size.
const BOOT: u64 = 512;

/// Whether `sector` (the first 512 bytes of a volume) is an NTFS boot sector.
pub fn is_ntfs_boot(sector: &[u8]) -> bool {
    sector.get(3..11) == Some(b"NTFS    ") && sector.get(510..512) == Some(&[0x55, 0xAA])
}

fn le32(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]).into())
}

fn le64(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// The byte range (start, length) of the NTFS volume on `dev`.
pub fn find_ntfs(dev: &mut impl Device) -> io::Result<(u64, u64)> {
    let sector = dev.sector_size();
    let mut s0 = [0u8; 512];
    dev.read_exact_at(0, &mut s0)?;
    if is_ntfs_boot(&s0) {
        return Ok((0, dev.len()));
    }
    if s0[510..512] != [0x55, 0xAA] {
        return Err(invalid(
            "neither an NTFS volume nor a disk with a partition table",
        ));
    }
    let mut parts = Vec::new();
    let mbr: Vec<(u8, u64, u64)> = (0..4)
        .map(|i| {
            let e = 446 + 16 * i;
            (s0[e + 4], le32(&s0, e + 8), le32(&s0, e + 12))
        })
        .collect();
    if mbr.iter().any(|&(ty, _, _)| ty == 0xEE) {
        gpt(dev, sector, &mut parts)?;
    } else {
        if mbr
            .iter()
            .any(|(ty, _, _)| matches!(ty, 0x05 | 0x0F | 0x85))
        {
            return Err(invalid(
                "the disk has an extended partition, which is not supported",
            ));
        }
        for (ty, lba, count) in mbr {
            if ty != 0 && count != 0 {
                parts.push((lba, count));
            }
        }
    }
    let mut found = Vec::new();
    for (lba, count) in parts {
        let (Some(start), Some(len)) = (lba.checked_mul(sector), count.checked_mul(sector)) else {
            continue;
        };
        if start.checked_add(len).is_none_or(|end| end > dev.len()) || len < BOOT {
            return Err(invalid(format!(
                "partition at sector {lba} of {count} sectors is past the end of the disk"
            )));
        }
        let mut boot = [0u8; 512];
        dev.read_exact_at(start, &mut boot)?;
        if is_ntfs_boot(&boot) {
            found.push((start, len));
        }
    }
    match found.as_slice() {
        [one] => Ok(*one),
        [] => Err(invalid("no NTFS partition on the disk")),
        _ => Err(invalid(
            "several NTFS partitions on the disk: choosing one is not supported",
        )),
    }
}

/// Appends the GPT's partitions (first LBA, sector count) to `out`.
fn gpt(dev: &mut impl Device, sector: u64, out: &mut Vec<(u64, u64)>) -> io::Result<()> {
    let mut h = [0u8; 512];
    dev.read_exact_at(sector, &mut h)?;
    if &h[..8] != b"EFI PART" {
        return Err(invalid("protective MBR without a GPT header"));
    }
    let table = le64(&h, 72);
    let count = le32(&h, 80);
    let size = le32(&h, 84);
    if !(128..=4096).contains(&size) || count > 1024 {
        return Err(invalid(format!(
            "GPT: unsupported table ({count} entries of {size} bytes)"
        )));
    }
    let mut entry = vec![0u8; size as usize];
    for i in 0..count {
        let at = table
            .checked_mul(sector)
            .and_then(|t| t.checked_add(i * size))
            .ok_or_else(|| invalid("GPT: table offset too large"))?;
        dev.read_exact_at(at, &mut entry)?;
        if entry[..16].iter().all(|&b| b == 0) {
            continue;
        }
        let (first, last) = (le64(&entry, 32), le64(&entry, 40));
        if last < first {
            return Err(invalid("GPT: partition ends before it starts"));
        }
        out.push((first, last - first + 1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::tests::Mem;

    fn boot() -> [u8; 512] {
        let mut b = [0u8; 512];
        b[3..11].copy_from_slice(b"NTFS    ");
        b[510] = 0x55;
        b[511] = 0xAA;
        b
    }

    fn mbr(entries: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut s = vec![0u8; 512];
        for (i, &(ty, lba, n)) in entries.iter().enumerate() {
            let e = 446 + 16 * i;
            s[e + 4] = ty;
            s[e + 8..e + 12].copy_from_slice(&lba.to_le_bytes());
            s[e + 12..e + 16].copy_from_slice(&n.to_le_bytes());
        }
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    #[test]
    fn a_raw_volume_is_its_own_partition() {
        let mut d = boot().to_vec();
        d.resize(4096, 0);
        assert_eq!(find_ntfs(&mut Mem(d)).unwrap(), (0, 4096));
    }

    #[test]
    fn finds_the_ntfs_partition_of_an_mbr_disk() {
        let mut d = mbr(&[(0x0B, 2, 2), (0x07, 4, 4)]);
        d.resize(8 * 512, 0);
        d[4 * 512..5 * 512].copy_from_slice(&boot());
        assert_eq!(find_ntfs(&mut Mem(d.clone())).unwrap(), (2048, 2048));

        // An extended partition may hold another one.
        let mut ext = mbr(&[(0x07, 4, 4), (0x0F, 2, 2)]);
        ext.extend(&d[512..]);
        assert!(find_ntfs(&mut Mem(ext)).is_err());

        // Two NTFS partitions: refused rather than guessed.
        d[2 * 512..3 * 512].copy_from_slice(&boot());
        assert!(find_ntfs(&mut Mem(d)).is_err());
    }

    /// A disk with 4096-byte logical sectors.
    struct Mem4k(Mem);

    impl Device for Mem4k {
        fn len(&self) -> u64 {
            self.0.len()
        }
        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.0.read_exact_at(offset, buf)
        }
        fn sector_size(&self) -> u64 {
            4096
        }
    }

    #[test]
    fn counts_in_the_disks_logical_sectors() {
        let mut d = mbr(&[(0x07, 2, 2)]);
        d.resize(4 * 4096, 0);
        d[2 * 4096..2 * 4096 + 512].copy_from_slice(&boot());
        assert_eq!(find_ntfs(&mut Mem4k(Mem(d))).unwrap(), (8192, 8192));
    }

    #[test]
    fn finds_the_ntfs_partition_of_a_gpt_disk() {
        let mut d = mbr(&[(0xEE, 1, 100)]);
        d.resize(16 * 512, 0);
        let h = &mut d[512..1024];
        h[..8].copy_from_slice(b"EFI PART");
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&4u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        let e = &mut d[1024 + 128..1024 + 256]; // second entry
        e[0] = 1;
        e[32..40].copy_from_slice(&8u64.to_le_bytes());
        e[40..48].copy_from_slice(&15u64.to_le_bytes());
        d[8 * 512..9 * 512].copy_from_slice(&boot());
        assert_eq!(find_ntfs(&mut Mem(d)).unwrap(), (4096, 4096));
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        assert!(find_ntfs(&mut Mem(vec![0; 512])).is_err());
        assert!(find_ntfs(&mut Mem(vec![0; 10])).is_err());
        let mut d = mbr(&[(0x07, 4, 100)]);
        d.resize(8 * 512, 0);
        assert!(find_ntfs(&mut Mem(d)).is_err()); // past the end
        let mut d = mbr(&[(0x07, 0xFFFF_FFFF, 0xFFFF_FFFF)]);
        d.resize(1024, 0);
        assert!(find_ntfs(&mut Mem(d)).is_err());
        let mut d = mbr(&[(0xEE, 1, 100)]);
        d.resize(4096, 0);
        assert!(find_ntfs(&mut Mem(d)).is_err()); // no GPT header
    }
}
