//! VHDX (spec: "[MS-VHDX]: Virtual Hard Disk v2 (VHDX) File Format", Microsoft): fixed
//! and dynamic disks. A differencing disk needs its parent, and a log that is not empty
//! holds writes that would have to be replayed first; both are refused.
//!
//! All fields are little-endian; structures are checksummed with CRC-32C. The first
//! MiB holds the file identifier, two headers (the valid one with the higher sequence
//! number is current) and two copies of the region table, which locates the block
//! allocation table (BAT) and the metadata region (block size, disk size, logical
//! sector size, whether there is a parent). The BAT has one entry per payload block,
//! with one sector bitmap entry (used only by differencing disks) after every
//! `chunk ratio` payload entries.

use crate::device::{Device, check_range, invalid, read_file_at};
use std::fs::File;
use std::io;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

// GUIDs as stored on disk (the first three fields little-endian).
const BAT: [u8; 16] = [
    0x66, 0x77, 0xC2, 0x2D, 0x23, 0xF6, 0x00, 0x42, 0x9D, 0x64, 0x11, 0x5E, 0x9B, 0xFD, 0x4A, 0x08,
]; // 2DC27766-F623-4200-9D64-115E9BFD4A08
const METADATA: [u8; 16] = [
    0x06, 0xA2, 0x7C, 0x8B, 0x90, 0x47, 0x9A, 0x4B, 0xB8, 0xFE, 0x57, 0x5F, 0x05, 0x0F, 0x88, 0x6E,
]; // 8B7CA206-4790-4B9A-B8FE-575F050F886E
const FILE_PARAMETERS: [u8; 16] = [
    0x37, 0x67, 0xA1, 0xCA, 0x36, 0xFA, 0x43, 0x4D, 0xB3, 0xB6, 0x33, 0xF0, 0xAA, 0x44, 0xE7, 0x6B,
]; // CAA16737-FA36-4D43-B3B6-33F0AA44E76B
const DISK_SIZE: [u8; 16] = [
    0x24, 0x42, 0xA5, 0x2F, 0x1B, 0xCD, 0x76, 0x48, 0xB2, 0x11, 0x5D, 0xBE, 0xD8, 0x3B, 0xF4, 0xB8,
]; // 2FA54224-CD1B-4876-B211-5DBED83BF4B8
const LOGICAL_SECTOR: [u8; 16] = [
    0x1D, 0xBF, 0x41, 0x81, 0x6F, 0xA9, 0x09, 0x47, 0xBA, 0x47, 0xF2, 0x33, 0xA8, 0xFA, 0xAB, 0x5F,
]; // 8141BF1D-A96F-4709-BA47-F233A8FAAB5F

/// Required metadata items that do not change how the disk is read.
const IGNORED: [[u8; 16]; 2] = [
    // Virtual Disk ID, BECA12AB-B2E6-4523-93EF-C309E000C746
    [
        0xAB, 0x12, 0xCA, 0xBE, 0xE6, 0xB2, 0x23, 0x45, 0x93, 0xEF, 0xC3, 0x09, 0xE0, 0x00, 0xC7,
        0x46,
    ],
    // Physical Sector Size, CDA348C7-445D-4471-9CC9-E9885251C556
    [
        0xC7, 0x48, 0xA3, 0xCD, 0x5D, 0x44, 0x71, 0x44, 0x9C, 0xC9, 0xE9, 0x88, 0x52, 0x51, 0xC5,
        0x56,
    ],
];

// Payload block states (the low three bits of a BAT entry).
const NOT_PRESENT: u64 = 0;
const UNDEFINED: u64 = 1;
const ZERO: u64 = 2;
const UNMAPPED: u64 = 3;
const FULLY_PRESENT: u64 = 6;
const PARTIALLY_PRESENT: u64 = 7;

pub struct Vhdx {
    file: File,
    file_len: u64,
    size: u64,
    sector: u64,
    block_size: u64,
    chunk_ratio: u64,
    bat: Vec<u64>,
}

fn le16(b: &[u8], at: usize) -> io::Result<u16> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| invalid("VHDX: truncated structure"))
}

fn le32(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| invalid("VHDX: truncated structure"))
}

fn le64(b: &[u8], at: usize) -> io::Result<u64> {
    b.get(at..at + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| invalid("VHDX: truncated structure"))
}

/// CRC-32C of `b` with its checksum field (4 bytes at offset 4) taken as zero.
fn checksum_ok(b: &[u8]) -> io::Result<bool> {
    let stored = le32(b, 4)?;
    let crc = crc32c::crc32c(b.get(..4).unwrap_or_default());
    let crc = crc32c::crc32c_append(crc, &[0; 4]);
    let crc = crc32c::crc32c_append(crc, b.get(8..).unwrap_or_default());
    Ok(crc == stored)
}

/// Whether `file` starts with the VHDX file identifier.
pub fn is_vhdx(file: &File) -> io::Result<bool> {
    if file.metadata()?.len() < 8 {
        return Ok(false);
    }
    let mut sig = [0u8; 8];
    read_file_at(file, 0, &mut sig)?;
    Ok(&sig == b"vhdxfile")
}

/// Reads `len` bytes at `offset` of `file`, which is `file_len` bytes long.
fn read_vec(file: &File, file_len: u64, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let n = usize::try_from(len).map_err(|_| invalid("VHDX: structure too large"))?;
    check_range(offset, n, file_len)?;
    let mut v = vec![0u8; n];
    read_file_at(file, offset, &mut v)?;
    Ok(v)
}

impl Vhdx {
    pub fn open(file: File) -> io::Result<Vhdx> {
        let file_len = file.metadata()?.len();
        if !is_vhdx(&file)? {
            return Err(invalid("VHDX: no file identifier (\"vhdxfile\")"));
        }

        // The current header: the valid one with the higher sequence number.
        let mut current: Option<(u64, Vec<u8>)> = None;
        for at in [64 * KIB, 128 * KIB] {
            let h = read_vec(&file, file_len, at, 4 * KIB)?;
            if h.get(..4) != Some(b"head") || !checksum_ok(&h)? {
                continue;
            }
            let seq = le64(&h, 8)?;
            // Which of the two is current cannot be told.
            if current
                .as_ref()
                .is_some_and(|(s, other)| seq == *s && h != *other)
            {
                return Err(invalid(
                    "VHDX: two different headers with the same sequence number",
                ));
            }
            if current.as_ref().is_none_or(|(s, _)| seq > *s) {
                current = Some((seq, h));
            }
        }
        let (_, h) = current.ok_or_else(|| invalid("VHDX: no valid header"))?;
        if le16(&h, 66)? != 1 {
            return Err(invalid(format!(
                "VHDX: unsupported version {}",
                le16(&h, 66)?
            )));
        }
        if h.get(48..64).is_some_and(|g| g.iter().any(|&b| b != 0)) {
            // Writes still in the log are not in the blocks yet; replaying them is
            // not supported (and the image must not be written).
            return Err(invalid(
                "VHDX: the log is not empty (the disk was not closed cleanly); \
                 attach a copy of the image in Windows, detach it, and use that copy",
            ));
        }

        // The region table: the first copy if valid, else the second.
        let mut regions = None;
        for at in [192 * KIB, 256 * KIB] {
            let r = read_vec(&file, file_len, at, 64 * KIB)?;
            if r.get(..4) == Some(b"regi") && checksum_ok(&r)? {
                regions = Some(r);
                break;
            }
        }
        let r = regions.ok_or_else(|| invalid("VHDX: no valid region table"))?;
        let count = le32(&r, 8)?;
        if count > 2047 {
            return Err(invalid("VHDX: too many regions"));
        }
        let (mut bat_at, mut meta_at) = (None, None);
        for i in 0..count as usize {
            let e = 16 + 32 * i;
            let guid = r.get(e..e + 16).unwrap_or_default();
            let region = (le64(&r, e + 16)?, u64::from(le32(&r, e + 24)?));
            if guid == BAT {
                bat_at = Some(region);
            } else if guid == METADATA {
                meta_at = Some(region);
            } else if le32(&r, e + 28)? & 1 != 0 {
                return Err(invalid("VHDX: unknown required region"));
            }
        }
        let (bat_off, bat_len) = bat_at.ok_or_else(|| invalid("VHDX: no BAT region"))?;
        let (meta_off, meta_len) = meta_at.ok_or_else(|| invalid("VHDX: no metadata region"))?;

        let meta = read_vec(&file, file_len, meta_off, meta_len)?;
        let p = Params::parse(&meta)?;

        // One sector bitmap entry per chunk; 2^23 sectors' worth of payload per chunk.
        let chunk_ratio = ((1u64 << 23) * p.sector) / p.block_size;
        let blocks = p.size.div_ceil(p.block_size);
        let entries = blocks
            .checked_add(blocks.saturating_sub(1) / chunk_ratio)
            .ok_or_else(|| invalid("VHDX: BAT too large"))?;
        let need = entries
            .checked_mul(8)
            .filter(|&n| n <= bat_len)
            .ok_or_else(|| invalid("VHDX: BAT region too small for the disk"))?;
        let raw = read_vec(&file, file_len, bat_off, need)?;
        let bat = raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        Ok(Vhdx {
            file,
            file_len,
            size: p.size,
            sector: p.sector,
            block_size: p.block_size,
            chunk_ratio,
            bat,
        })
    }
}

/// What the metadata region says about the disk.
struct Params {
    block_size: u64,
    size: u64,
    sector: u64,
}

impl Params {
    fn parse(meta: &[u8]) -> io::Result<Params> {
        if meta.get(..8) != Some(b"metadata") {
            return Err(invalid("VHDX: no metadata table"));
        }
        let count = le16(meta, 10)?;
        if count > 2047 {
            return Err(invalid("VHDX: too many metadata items"));
        }
        let (mut block_size, mut size, mut sector) = (None, None, None);
        for i in 0..count as usize {
            let e = 32 + 32 * i;
            let id = meta.get(e..e + 16).unwrap_or_default();
            let off = le32(meta, e + 16)? as usize;
            let len = le32(meta, e + 20)? as usize;
            let flags = le32(meta, e + 24)?;
            let item = off
                .checked_add(len)
                .and_then(|end| meta.get(off..end))
                .ok_or_else(|| invalid("VHDX: metadata item past its region"))?;
            if id == FILE_PARAMETERS {
                if le32(item, 4)? & 2 != 0 {
                    return Err(invalid(
                        "VHDX: differencing disks (with a parent disk) are not supported",
                    ));
                }
                block_size = Some(u64::from(le32(item, 0)?));
            } else if id == DISK_SIZE {
                size = Some(le64(item, 0)?);
            } else if id == LOGICAL_SECTOR {
                sector = Some(u64::from(le32(item, 0)?));
            } else if flags & 4 != 0 && !IGNORED.iter().any(|g| g == id) {
                // Among required items not known here is the parent locator, which a
                // disk without a parent does not have.
                return Err(invalid("VHDX: unknown required metadata item"));
            }
        }
        let missing = || invalid("VHDX: missing metadata item");
        let p = Params {
            block_size: block_size.ok_or_else(missing)?,
            size: size.ok_or_else(missing)?,
            sector: sector.ok_or_else(missing)?,
        };
        if !(MIB..=256 * MIB).contains(&p.block_size) || !p.block_size.is_power_of_two() {
            return Err(invalid(format!("VHDX: bad block size {}", p.block_size)));
        }
        if p.sector != 512 && p.sector != 4096 {
            return Err(invalid(format!(
                "VHDX: bad logical sector size {}",
                p.sector
            )));
        }
        if p.size == 0 || !p.size.is_multiple_of(p.sector) || p.size > 64 * MIB * MIB {
            return Err(invalid(format!("VHDX: bad disk size {}", p.size)));
        }
        Ok(p)
    }
}

impl Device for Vhdx {
    fn len(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u64 {
        self.sector
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let block = pos / self.block_size;
            let in_block = pos % self.block_size;
            let n = ((self.block_size - in_block) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + n];
            // Cannot overflow: block < 2^26 (64 TiB disks, 1 MiB blocks).
            let index = usize::try_from(block + block / self.chunk_ratio)
                .map_err(|_| invalid("VHDX: block index too large"))?;
            let entry = *self
                .bat
                .get(index)
                .ok_or_else(|| invalid("VHDX: read past the BAT"))?;
            match entry & 7 {
                // Never written, discarded or zeroed: reads as zeros.
                NOT_PRESENT | UNDEFINED | ZERO | UNMAPPED => out.fill(0),
                FULLY_PRESENT => {
                    // The first MiB holds the headers: no block can be there.
                    if entry >> 20 == 0 {
                        return Err(invalid("VHDX: block inside the header area"));
                    }
                    let at = (entry >> 20)
                        .checked_mul(MIB)
                        .and_then(|b| b.checked_add(in_block))
                        .ok_or_else(|| invalid("VHDX: block offset too large"))?;
                    check_range(at, n, self.file_len)?;
                    read_file_at(&self.file, at, out)?;
                }
                PARTIALLY_PRESENT => {
                    return Err(invalid(
                        "VHDX: partially present block (differencing disks are not supported)",
                    ));
                }
                s => return Err(invalid(format!("VHDX: bad block state {s}"))),
            }
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn put16(b: &mut [u8], at: usize, v: u16) {
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put32(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], at: usize, v: u64) {
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn seal(b: &mut [u8]) {
        put32(b, 4, 0);
        let c = crc32c::crc32c(b);
        put32(b, 4, c);
    }

    const META_AT: usize = MIB as usize;
    const BAT_AT: usize = 2 * MIB as usize;

    /// A dynamic VHDX of three 1 MiB blocks with 512-byte sectors: block 0 fully
    /// present at 3 MiB, block 1 not present, block 2 fully present at 4 MiB. Returns
    /// the image and the disk it holds.
    fn image(sector: u32) -> (Vec<u8>, Vec<u8>) {
        let bs = MIB as usize;
        let mut img = vec![0u8; 5 * bs];
        img[..8].copy_from_slice(b"vhdxfile");
        for (at, seq) in [(64 * 1024, 1u64), (128 * 1024, 2)] {
            let h = &mut img[at..at + 4096];
            h[..4].copy_from_slice(b"head");
            put64(h, 8, seq);
            put16(h, 66, 1);
            seal(h);
        }
        for at in [192 * 1024, 256 * 1024] {
            let r = &mut img[at..at + 65536];
            r[..4].copy_from_slice(b"regi");
            put32(r, 8, 2);
            r[16..32].copy_from_slice(&BAT);
            put64(r, 32, BAT_AT as u64);
            put32(r, 40, MIB as u32);
            put32(r, 44, 1);
            r[48..64].copy_from_slice(&METADATA);
            put64(r, 64, META_AT as u64);
            put32(r, 72, MIB as u32);
            put32(r, 76, 1);
            seal(r);
        }
        let m = &mut img[META_AT..META_AT + bs];
        m[..8].copy_from_slice(b"metadata");
        put16(m, 10, 3);
        let items: [(&[u8; 16], usize, usize); 3] = [
            (&FILE_PARAMETERS, 65536, 8),
            (&DISK_SIZE, 65536 + 8, 8),
            (&LOGICAL_SECTOR, 65536 + 16, 4),
        ];
        for (i, (id, off, len)) in items.iter().enumerate() {
            let e = 32 + 32 * i;
            m[e..e + 16].copy_from_slice(*id);
            put32(m, e + 16, *off as u32);
            put32(m, e + 20, *len as u32);
            put32(m, e + 24, 4);
        }
        put32(m, 65536, MIB as u32);
        put64(m, 65536 + 8, 3 * MIB);
        put32(m, 65536 + 16, sector);
        let b = &mut img[BAT_AT..BAT_AT + 24];
        put64(b, 0, (3 << 20) | FULLY_PRESENT);
        put64(b, 8, NOT_PRESENT);
        put64(b, 16, (4 << 20) | FULLY_PRESENT);
        let mut disk = vec![0u8; 3 * bs];
        for (i, x) in disk.iter_mut().enumerate() {
            if i < bs || i >= 2 * bs {
                *x = (i % 253) as u8 + 1;
            }
        }
        img[3 * bs..4 * bs].copy_from_slice(&disk[..bs]);
        img[4 * bs..5 * bs].copy_from_slice(&disk[2 * bs..]);
        (img, disk)
    }

    fn write(bytes: &[u8]) -> File {
        let mut t = tempfile::tempfile().unwrap();
        t.write_all(bytes).unwrap();
        t
    }

    #[test]
    fn reads_a_dynamic_vhdx() {
        let (img, disk) = image(512);
        let mut v = Vhdx::open(write(&img)).unwrap();
        assert_eq!((v.len(), v.sector_size()), (3 * MIB, 512));
        let mut all = vec![0u8; disk.len()];
        v.read_exact_at(0, &mut all).unwrap();
        assert_eq!(all, disk);
        let mut part = vec![0u8; 5000];
        v.read_exact_at(MIB - 1000, &mut part).unwrap();
        assert_eq!(part, disk[MIB as usize - 1000..MIB as usize + 4000]);
        assert!(v.read_exact_at(3 * MIB - 1, &mut [0; 2]).is_err());
        assert_eq!(
            Vhdx::open(write(&image(4096).0)).unwrap().sector_size(),
            4096
        );
    }

    #[test]
    fn takes_the_valid_header_with_the_higher_sequence_number() {
        let (mut img, _) = image(512);
        // The same sequence number: fine for two equal headers, refused for different ones.
        let (h1, h2) = (64 * 1024, 128 * 1024);
        let mut same = img.clone();
        same.copy_within(h1..h1 + 4096, h2);
        Vhdx::open(write(&same)).unwrap();
        same[h2 + 100] ^= 1;
        seal(&mut same[h2..h2 + 4096]);
        assert!(Vhdx::open(write(&same)).is_err());

        // Header 2 (sequence 2) is current; with a log in it, the disk is refused.
        img[h2 + 48] = 1;
        seal(&mut img[h2..h2 + 4096]);
        assert!(Vhdx::open(write(&img)).is_err());
        // Broken, header 2 is skipped and header 1 (no log) is used.
        img[h2 + 100] ^= 1;
        Vhdx::open(write(&img)).unwrap();
        // With both broken, there is no header.
        img[64 * 1024 + 100] ^= 1;
        assert!(Vhdx::open(write(&img)).is_err());
    }

    #[test]
    fn refuses_malformed_images() {
        let open = |img: &[u8]| Vhdx::open(write(img)).map(|_| ());
        let (img, _) = image(512);

        // A parent disk.
        let mut bad = img.clone();
        put32(&mut bad, META_AT + 65536 + 4, 2);
        assert!(open(&bad).is_err());

        // Both region tables broken.
        let mut bad = img.clone();
        bad[192 * 1024 + 20] ^= 1;
        bad[256 * 1024 + 20] ^= 1;
        assert!(open(&bad).is_err());
        // Only the first: the second copy is used.
        let mut ok = img.clone();
        ok[192 * 1024 + 20] ^= 1;
        open(&ok).unwrap();

        // A block size that is not a power of two, a sector size that does not exist.
        let mut bad = img.clone();
        put32(&mut bad, META_AT + 65536, 3 * MIB as u32);
        assert!(open(&bad).is_err());
        let mut bad = img.clone();
        put32(&mut bad, META_AT + 65536 + 16, 1000);
        assert!(open(&bad).is_err());

        // A metadata item past its region.
        let mut bad = img.clone();
        put32(&mut bad, META_AT + 32 + 16, u32::MAX);
        assert!(open(&bad).is_err());

        // A disk larger than the BAT region covers.
        let mut bad = img.clone();
        put64(&mut bad, META_AT + 65536 + 8, 64 * MIB * MIB);
        assert!(open(&bad).is_err());

        // A block past the end of the file, a partially present block, a bad state:
        // the disk opens, reading the block fails.
        for entry in [
            (1000 << 20) | FULLY_PRESENT,
            FULLY_PRESENT, // at 0: the headers, not data
            PARTIALLY_PRESENT,
            4,
            u64::MAX,
        ] {
            let mut bad = img.clone();
            put64(&mut bad, BAT_AT, entry);
            let mut v = Vhdx::open(write(&bad)).unwrap();
            assert!(v.read_exact_at(0, &mut [0; 16]).is_err(), "{entry:#x}");
        }

        assert!(open(b"vhdxfile").is_err());
        assert!(open(&[0u8; 4096]).is_err());
    }
}
