//! VHD (Virtual Hard Disk, the older format; spec: "Virtual Hard Disk Image Format
//! Specification", Microsoft, 2006): fixed and dynamic disks. A differencing disk needs
//! its parent and is refused.
//!
//! All fields are big-endian. A fixed disk is the raw disk followed by a 512-byte
//! footer. A dynamic disk is a copy of the footer, a dynamic header, a block
//! allocation table (BAT) of 32-bit sector offsets, then the blocks in any order, each a
//! sector bitmap followed by the block's data; the footer ends the file.

use crate::device::{Device, check_range, invalid, read_file_at};
use std::fs::File;
use std::io;

const SECTOR: u64 = 512;
const UNALLOCATED: u32 = 0xFFFF_FFFF;
/// Sector bitmaps kept in memory. Each is 512 bytes for the usual 2 MiB blocks; reads
/// of a volume tend to stay within a few blocks at a time.
const BITMAPS: usize = 64;

pub struct Vhd {
    file: File,
    file_len: u64,
    size: u64,
    layout: Layout,
}

enum Layout {
    Fixed,
    Dynamic {
        block_size: u64,
        /// Bytes of a block's sector bitmap, padded to a sector.
        bitmap_len: u64,
        bat: Vec<u32>,
        /// Most recently used first: (block, bitmap).
        bitmaps: Vec<(usize, Vec<u8>)>,
    },
}

fn be32(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| invalid("VHD: truncated structure"))
}

fn be64(b: &[u8], at: usize) -> io::Result<u64> {
    b.get(at..at + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or_else(|| invalid("VHD: truncated structure"))
}

/// The VHD checksum: the one's complement of the byte sum with the checksum field
/// (`at`, 4 bytes) taken as zero.
fn checksum_ok(b: &[u8], at: usize) -> io::Result<bool> {
    let sum = b
        .iter()
        .enumerate()
        .filter(|(i, _)| !(at..at + 4).contains(i))
        .fold(0u32, |s, (_, &x)| s.wrapping_add(u32::from(x)));
    Ok(!sum == be32(b, at)?)
}

/// Whether the last 512 bytes of `file` are a VHD footer.
pub fn is_vhd(file: &File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    if len < SECTOR {
        return Ok(false);
    }
    let mut cookie = [0u8; 8];
    read_file_at(file, len - SECTOR, &mut cookie)?;
    Ok(&cookie == b"conectix")
}

impl Vhd {
    pub fn open(file: File) -> io::Result<Vhd> {
        let file_len = file.metadata()?.len();
        if file_len < SECTOR {
            return Err(invalid("VHD: file shorter than its footer"));
        }
        let mut footer = [0u8; 512];
        read_file_at(&file, file_len - SECTOR, &mut footer)?;
        Vhd::from_footer(file, file_len, &footer)
    }

    fn from_footer(file: File, file_len: u64, footer: &[u8]) -> io::Result<Vhd> {
        if footer.get(..8) != Some(b"conectix") {
            return Err(invalid("VHD: no footer (cookie \"conectix\")"));
        }
        if !checksum_ok(footer, 64)? {
            return Err(invalid("VHD: footer checksum mismatch"));
        }
        let size = be64(footer, 48)?;
        let data_offset = be64(footer, 16)?;
        let layout = match be32(footer, 60)? {
            2 => {
                // The disk is the file without its footer.
                if size != file_len - SECTOR {
                    return Err(invalid(format!(
                        "VHD: fixed disk of {size} bytes in a file of {file_len} bytes"
                    )));
                }
                Layout::Fixed
            }
            3 => Vhd::dynamic(&file, file_len, data_offset, size)?,
            4 => {
                return Err(invalid(
                    "VHD: differencing disks (with a parent disk) are not supported",
                ));
            }
            t => return Err(invalid(format!("VHD: unknown disk type {t}"))),
        };
        Ok(Vhd {
            file,
            file_len,
            size,
            layout,
        })
    }

    fn dynamic(file: &File, file_len: u64, header_at: u64, size: u64) -> io::Result<Layout> {
        let mut h = [0u8; 1024];
        check_range(header_at, h.len(), file_len)?;
        read_file_at(file, header_at, &mut h)?;
        if h.get(..8) != Some(b"cxsparse") {
            return Err(invalid("VHD: no dynamic disk header (cookie \"cxsparse\")"));
        }
        if !checksum_ok(&h, 36)? {
            return Err(invalid("VHD: dynamic disk header checksum mismatch"));
        }
        let bat_at = be64(&h, 16)?;
        let entries = be32(&h, 28)? as u64;
        let block_size = be32(&h, 32)? as u64;
        if block_size == 0 || !block_size.is_multiple_of(SECTOR) {
            return Err(invalid(format!("VHD: bad block size {block_size}")));
        }
        // The table must cover the disk; it need not be larger than that.
        let needed = size.div_ceil(block_size);
        if entries < needed {
            return Err(invalid(format!(
                "VHD: {entries} table entries for {needed} blocks"
            )));
        }
        let bat_len = needed
            .checked_mul(4)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("VHD: block table too large"))?;
        check_range(bat_at, bat_len, file_len)?;
        let mut raw = vec![0u8; bat_len];
        read_file_at(file, bat_at, &mut raw)?;
        let bat = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
            .collect();
        let sectors = block_size / SECTOR;
        Ok(Layout::Dynamic {
            block_size,
            bitmap_len: sectors.div_ceil(8).div_ceil(SECTOR) * SECTOR,
            bat,
            bitmaps: Vec::new(),
        })
    }
}

impl Device for Vhd {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let Layout::Dynamic {
            block_size,
            bitmap_len,
            bat,
            bitmaps,
        } = &mut self.layout
        else {
            return read_file_at(&self.file, offset, buf);
        };
        let (block_size, bitmap_len) = (*block_size, *bitmap_len);
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let block = usize::try_from(pos / block_size)
                .map_err(|_| invalid("VHD: block index too large"))?;
            let in_block = pos % block_size;
            let n = ((block_size - in_block) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + n];
            let entry = *bat
                .get(block)
                .ok_or_else(|| invalid("VHD: read past the block table"))?;
            if entry == UNALLOCATED {
                // A block never written reads as zeros.
                out.fill(0);
            } else {
                let base = u64::from(entry) * SECTOR;
                let data_at = base + bitmap_len + in_block;
                // Blocks lie before the footer.
                check_range(data_at, n, self.file_len - SECTOR)?;
                read_file_at(&self.file, data_at, out)?;
                let bitmap = match bitmaps.iter().position(|(b, _)| *b == block) {
                    Some(i) => {
                        let hit = bitmaps.remove(i);
                        bitmaps.insert(0, hit);
                        &bitmaps[0].1
                    }
                    None => {
                        let mut bm = vec![0u8; bitmap_len as usize];
                        read_file_at(&self.file, base, &mut bm)?;
                        if bitmaps.len() >= BITMAPS {
                            bitmaps.pop();
                        }
                        bitmaps.insert(0, (block, bm));
                        &bitmaps[0].1
                    }
                };
                zero_absent(bitmap, in_block, out);
            }
            done += n;
        }
        Ok(())
    }
}

/// Zeroes the sectors of `out` (which starts `in_block` bytes into its block) whose bit
/// in the block's sector bitmap is clear: a dynamic disk's sector that was never written
/// reads as zeros, whatever the block holds there.
fn zero_absent(bitmap: &[u8], in_block: u64, out: &mut [u8]) {
    let mut at = 0usize;
    while at < out.len() {
        let pos = in_block + at as u64;
        let sector = pos / SECTOR;
        let end = ((sector + 1) * SECTOR - in_block) as usize;
        let end = end.min(out.len());
        // The bitmap covers every sector of the block (bitmap_len was sized from it).
        let byte = bitmap.get((sector / 8) as usize).copied().unwrap_or(0);
        if byte & (0x80 >> (sector % 8)) == 0 {
            out[at..end].fill(0);
        }
        at = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn put32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    fn put64(b: &mut [u8], at: usize, v: u64) {
        b[at..at + 8].copy_from_slice(&v.to_be_bytes());
    }
    fn seal(b: &mut [u8], at: usize) {
        put32(b, at, 0);
        let sum = b.iter().fold(0u32, |s, &x| s.wrapping_add(u32::from(x)));
        put32(b, at, !sum);
    }

    fn footer(kind: u32, size: u64, data_offset: u64) -> Vec<u8> {
        let mut f = vec![0u8; 512];
        f[..8].copy_from_slice(b"conectix");
        put64(&mut f, 16, data_offset);
        put64(&mut f, 40, size);
        put64(&mut f, 48, size);
        put32(&mut f, 60, kind);
        seal(&mut f, 64);
        f
    }

    fn write(bytes: &[u8]) -> File {
        let mut t = tempfile::tempfile().unwrap();
        t.write_all(bytes).unwrap();
        t
    }

    /// A dynamic disk of three 4 KiB blocks: block 0 allocated with every sector
    /// present, block 1 unallocated, block 2 allocated with only its second sector
    /// present.
    fn dynamic_image() -> (Vec<u8>, Vec<u8>) {
        let bs = 4096u64;
        let size = 3 * bs;
        let mut img = footer(3, size, 512);
        let mut h = vec![0u8; 1024];
        h[..8].copy_from_slice(b"cxsparse");
        put64(&mut h, 8, u64::MAX);
        put64(&mut h, 16, 1536); // BAT right after the header
        put32(&mut h, 28, 3);
        put32(&mut h, 32, bs as u32);
        seal(&mut h, 36);
        img.extend(&h);
        let mut bat = vec![0u8; 512];
        // Each block: one sector of bitmap, then 8 sectors of data.
        put32(&mut bat, 0, 4); // block 0 at sector 4 (byte 2048)
        put32(&mut bat, 4, UNALLOCATED);
        put32(&mut bat, 8, 4 + 9); // block 2 right after block 0
        img.extend(&bat);
        let mut disk = vec![0u8; size as usize];
        for (i, b) in disk.iter_mut().enumerate().take(bs as usize) {
            *b = (i % 251) as u8 + 1;
        }
        let mut bm0 = vec![0u8; 512];
        bm0[0] = 0xFF;
        img.extend(&bm0);
        img.extend(&disk[..bs as usize]);
        let mut bm2 = vec![0u8; 512];
        bm2[0] = 0x40; // only sector 1
        img.extend(&bm2);
        // Garbage everywhere in block 2: only sector 1 must come through.
        let block2: Vec<u8> = (0..bs).map(|i| (i % 7) as u8 + 0x10).collect();
        disk[(2 * bs + 512) as usize..(2 * bs + 1024) as usize].copy_from_slice(&block2[512..1024]);
        img.extend(&block2);
        img.extend(footer(3, size, 512));
        (img, disk)
    }

    #[test]
    fn reads_a_dynamic_disk() {
        let (img, disk) = dynamic_image();
        let mut v = Vhd::open(write(&img)).unwrap();
        assert_eq!(v.len(), disk.len() as u64);
        let mut all = vec![0u8; disk.len()];
        v.read_exact_at(0, &mut all).unwrap();
        assert_eq!(all, disk);
        let mut part = vec![0u8; 700];
        v.read_exact_at(2 * 4096 + 300, &mut part).unwrap();
        assert_eq!(part, disk[2 * 4096 + 300..2 * 4096 + 1000]);
        assert!(v.read_exact_at(disk.len() as u64 - 1, &mut [0; 2]).is_err());
    }

    #[test]
    fn reads_a_fixed_disk() {
        let disk: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
        let mut img = disk.clone();
        img.extend(footer(2, 4096, u64::MAX));
        let mut v = Vhd::open(write(&img)).unwrap();
        let mut buf = vec![0u8; 100];
        v.read_exact_at(4000 - 4, &mut buf).unwrap();
        assert_eq!(buf, disk[3996..4096]);
        assert!(v.read_exact_at(4000, &mut buf).is_err());
    }

    #[test]
    fn refuses_malformed_images() {
        let (img, _) = dynamic_image();
        let n = img.len();
        let open = |img: &[u8]| Vhd::open(write(img)).map(|_| ());

        let mut bad = img.clone();
        bad[n - 512 + 50] ^= 1; // footer checksum
        assert!(open(&bad).is_err());

        let mut bad = img.clone();
        bad[512 + 100] ^= 1; // header checksum
        assert!(open(&bad).is_err());

        // Differencing disk.
        let mut bad = img.clone();
        bad.truncate(n - 512);
        bad.extend(footer(4, 3 * 4096, 512));
        assert!(open(&bad).is_err());

        // Header offset past the end.
        let mut bad = img.clone();
        bad.truncate(n - 512);
        bad.extend(footer(3, 3 * 4096, u64::MAX - 10));
        assert!(open(&bad).is_err());

        // A disk larger than its table covers.
        let mut bad = img.clone();
        bad.truncate(n - 512);
        bad.extend(footer(3, 4 * 4096, 512));
        assert!(open(&bad).is_err());

        // A block pointing past the end of the file opens, but reading it fails.
        let mut bad = img.clone();
        put32(&mut bad, 1536 + 8, 0x7FFF_FFFF);
        let mut v = Vhd::open(write(&bad)).unwrap();
        assert!(v.read_exact_at(2 * 4096, &mut [0; 16]).is_err());

        assert!(open(b"short").is_err());
        assert!(open(&[0u8; 1024]).is_err());
    }
}
