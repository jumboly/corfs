use crate::{Error, Result, crc32c};

pub const HEADER_LEN: usize = 64;
pub const EXTENT_LEN: usize = 20;
pub const MAGIC: [u8; 8] = *b"\x89CORFS\r\n";
const VERSION: u32 = 1;
const FLAG_CASE_INSENSITIVE: u32 = 1;

/// A byte range of the archive plus the CRC-32C of its contents (spec §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Extent {
    pub offset: u64,
    pub length: u64,
    pub crc32c: u32,
}

impl Extent {
    /// `offset + length`, or `None` if it overflows (only possible for corrupt data).
    pub fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.length)
    }

    /// Every extent must lie in `[64, archive_length]` (spec §3, §5).
    pub fn check_within(&self, archive_length: u64) -> Result<()> {
        match self.end() {
            Some(end) if self.offset >= HEADER_LEN as u64 && end <= archive_length => Ok(()),
            _ => Err(Error::Corrupt("extent out of archive range")),
        }
    }

    pub(crate) fn decode(b: &[u8; EXTENT_LEN]) -> Extent {
        let mut off = [0u8; 8];
        let mut len = [0u8; 8];
        let mut crc = [0u8; 4];
        off.copy_from_slice(&b[..8]);
        len.copy_from_slice(&b[8..16]);
        crc.copy_from_slice(&b[16..]);
        Extent {
            offset: u64::from_le_bytes(off),
            length: u64::from_le_bytes(len),
            crc32c: u32::from_le_bytes(crc),
        }
    }

    pub(crate) fn encode(&self) -> [u8; EXTENT_LEN] {
        let mut b = [0u8; EXTENT_LEN];
        b[..8].copy_from_slice(&self.offset.to_le_bytes());
        b[8..16].copy_from_slice(&self.length.to_le_bytes());
        b[16..].copy_from_slice(&self.crc32c.to_le_bytes());
        b
    }
}

/// The fixed 64-byte archive header (spec §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Header {
    pub archive_length: u64,
    pub file_count: u64,
    pub root: Extent,
    /// Header flag bit 0: paths are stored folded to ASCII lower case and looked up
    /// ignoring ASCII case (spec §6.4).
    pub case_insensitive: bool,
}

impl Header {
    /// Parses the first 64 bytes of `bytes` and performs every check of spec §3
    /// except comparing `archive_length` with the real length, which only the
    /// driver can know.
    pub fn parse(bytes: &[u8]) -> Result<Header> {
        let h: &[u8; HEADER_LEN] = bytes
            .get(..HEADER_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or(Error::Truncated)?;
        // Check order follows the spec so that e.g. a foreign file reports BadMagic, not a CRC error.
        if h[..8] != MAGIC {
            return Err(Error::BadMagic);
        }
        // Version before CRC (spec §3): a future version may lay out the rest differently
        // and should still be reported as such.
        let version = u32_at(h, 8);
        if version != VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        if crc32c(&h[..60]) != u32_at(h, 60) {
            return Err(Error::ChecksumMismatch);
        }
        let flags = u32_at(h, 12);
        // Flags change how lookups work, so an unknown one cannot be ignored.
        if flags & !FLAG_CASE_INSENSITIVE != 0 {
            return Err(Error::UnsupportedFlags(flags));
        }
        if h[52..60].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("non-zero header padding"));
        }
        let root_bytes: &[u8; EXTENT_LEN] = h[32..52].try_into().map_err(|_| Error::Truncated)?;
        let header = Header {
            archive_length: u64_at(h, 16),
            file_count: u64_at(h, 24),
            root: Extent::decode(root_bytes),
            case_insensitive: flags & FLAG_CASE_INSENSITIVE != 0,
        };
        header.root.check_within(header.archive_length)?;
        Ok(header)
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[..8].copy_from_slice(&MAGIC);
        h[8..12].copy_from_slice(&VERSION.to_le_bytes());
        let flags = if self.case_insensitive {
            FLAG_CASE_INSENSITIVE
        } else {
            0
        };
        h[12..16].copy_from_slice(&flags.to_le_bytes());
        h[16..24].copy_from_slice(&self.archive_length.to_le_bytes());
        h[24..32].copy_from_slice(&self.file_count.to_le_bytes());
        h[32..52].copy_from_slice(&self.root.encode());
        let crc = crc32c(&h[..60]);
        h[60..].copy_from_slice(&crc.to_le_bytes());
        h
    }
}

// Offsets are compile-time constants inside a fixed 64-byte array, so these cannot fail.
fn u32_at(h: &[u8; HEADER_LEN], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&h[at..at + 4]);
    u32::from_le_bytes(b)
}

fn u64_at(h: &[u8; HEADER_LEN], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&h[at..at + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Header {
        Header {
            archive_length: 1000,
            file_count: 3,
            root: Extent {
                offset: 900,
                length: 100,
                crc32c: 0xDEAD_BEEF,
            },
            case_insensitive: false,
        }
    }

    // Re-seal the header CRC so a test can target a check that comes after the CRC check.
    fn reseal(mut h: [u8; HEADER_LEN]) -> [u8; HEADER_LEN] {
        let crc = crc32c(&h[..60]);
        h[60..].copy_from_slice(&crc.to_le_bytes());
        h
    }

    #[test]
    fn round_trip() {
        let h = sample();
        let bytes = h.encode();
        assert_eq!(&bytes[..8], b"\x89CORFS\r\n");
        assert_eq!(Header::parse(&bytes), Ok(h));
        // Trailing bytes (e.g. a larger first read) are ignored.
        let mut longer = bytes.to_vec();
        longer.extend_from_slice(&[1, 2, 3]);
        assert_eq!(Header::parse(&longer), Ok(h));
    }

    #[test]
    fn layout_is_pinned() {
        let b = sample().encode();
        assert_eq!(&b[8..12], &1u32.to_le_bytes());
        assert_eq!(&b[16..24], &1000u64.to_le_bytes());
        assert_eq!(&b[24..32], &3u64.to_le_bytes());
        assert_eq!(&b[32..40], &900u64.to_le_bytes());
        assert_eq!(&b[40..48], &100u64.to_le_bytes());
        assert_eq!(&b[48..52], &0xDEAD_BEEFu32.to_le_bytes());
        assert!(b[12..16].iter().chain(&b[52..60]).all(|&x| x == 0));
        let ci = Header {
            case_insensitive: true,
            ..sample()
        };
        let b = ci.encode();
        assert_eq!(&b[12..16], &1u32.to_le_bytes());
        assert_eq!(Header::parse(&b), Ok(ci));
    }

    #[test]
    fn truncated() {
        assert_eq!(
            Header::parse(&sample().encode()[..63]),
            Err(Error::Truncated)
        );
        assert_eq!(Header::parse(&[]), Err(Error::Truncated));
    }

    #[test]
    fn bad_magic() {
        let mut b = sample().encode();
        b[1] = b'X';
        assert_eq!(Header::parse(&reseal(b)), Err(Error::BadMagic));
    }

    #[test]
    fn bad_crc() {
        let mut b = sample().encode();
        b[30] ^= 1;
        assert_eq!(Header::parse(&b), Err(Error::ChecksumMismatch));
        let mut b = sample().encode();
        b[63] ^= 0x80;
        assert_eq!(Header::parse(&b), Err(Error::ChecksumMismatch));
    }

    #[test]
    fn bad_version() {
        let mut b = sample().encode();
        b[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(Header::parse(&reseal(b)), Err(Error::UnsupportedVersion(2)));
        // Checked before the CRC, so a future header with a different CRC still says so.
        b[30] ^= 1;
        assert_eq!(Header::parse(&b), Err(Error::UnsupportedVersion(2)));
    }

    #[test]
    fn unknown_flags() {
        for flags in [2u32, 3, 0x8000_0000] {
            let mut b = sample().encode();
            b[12..16].copy_from_slice(&flags.to_le_bytes());
            assert_eq!(
                Header::parse(&reseal(b)),
                Err(Error::UnsupportedFlags(flags))
            );
        }
    }

    #[test]
    fn non_zero_padding() {
        for at in [52, 55, 59] {
            let mut b = sample().encode();
            b[at] = 1;
            assert!(
                matches!(Header::parse(&reseal(b)), Err(Error::Corrupt(_))),
                "{at}"
            );
        }
    }

    #[test]
    fn root_out_of_range() {
        let bad = [
            Extent {
                offset: 63,
                length: 8,
                crc32c: 0,
            },
            Extent {
                offset: 993,
                length: 8,
                crc32c: 0,
            },
            Extent {
                offset: u64::MAX,
                length: 2,
                crc32c: 0,
            },
            Extent {
                offset: 64,
                length: u64::MAX,
                crc32c: 0,
            },
        ];
        for root in bad {
            let h = Header { root, ..sample() };
            assert!(
                matches!(Header::parse(&h.encode()), Err(Error::Corrupt(_))),
                "{root:?}"
            );
        }
        // Edge: exactly at the end is fine.
        let h = Header {
            root: Extent {
                offset: 992,
                length: 8,
                crc32c: 0,
            },
            ..sample()
        };
        assert_eq!(Header::parse(&h.encode()), Ok(h));
    }

    #[test]
    fn extent_end_and_within() {
        let e = Extent {
            offset: 64,
            length: 0,
            crc32c: 0,
        };
        assert_eq!(e.end(), Some(64));
        assert!(e.check_within(64).is_ok());
        assert!(e.check_within(63).is_err());
        assert_eq!(
            Extent {
                offset: u64::MAX,
                length: 1,
                crc32c: 0
            }
            .end(),
            None
        );
    }
}
