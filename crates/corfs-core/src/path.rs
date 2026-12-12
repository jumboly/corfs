use crate::{Error, Result};

pub const MAX_PATH_LEN: usize = 4096;

/// Checks one path against spec §6. Set-level rules (uniqueness, no path being a
/// directory prefix of another) need the whole path set and are the builder's job.
pub fn validate_path(path: &[u8]) -> Result<()> {
    if path.is_empty() {
        return Err(Error::InvalidPath("empty"));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(Error::InvalidPath("longer than 4096 bytes"));
    }
    let s = std::str::from_utf8(path).map_err(|_| Error::InvalidPath("not UTF-8"))?;
    if s.contains('\0') {
        return Err(Error::InvalidPath("contains NUL"));
    }
    if s.starts_with('/') || s.ends_with('/') {
        return Err(Error::InvalidPath("leading or trailing '/'"));
    }
    for component in s.split('/') {
        match component {
            "" => return Err(Error::InvalidPath("empty component")),
            "." | ".." => return Err(Error::InvalidPath("'.' or '..' component")),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts() {
        for p in [
            "a",
            "a/b/c.txt",
            "日本語/ファイル.txt",
            "...",
            ".hidden/..x/x..",
            "a b/\u{1F600}",
        ] {
            assert_eq!(validate_path(p.as_bytes()), Ok(()), "{p}");
        }
        assert_eq!(validate_path(&[b'x'; 4096]), Ok(()));
        // 4096 bytes made of 3-byte characters plus one ASCII byte.
        let mut jp = "あ".repeat(1365);
        jp.push('x');
        assert_eq!(jp.len(), 4096);
        assert_eq!(validate_path(jp.as_bytes()), Ok(()));
    }

    #[test]
    fn rejects() {
        let bad: &[&[u8]] = &[
            b"",
            b"/a",
            b"a/",
            b"/",
            b"a//b",
            b".",
            b"..",
            b"a/./b",
            b"a/../b",
            b"a/.",
            b"../a",
            b"a\0b",
            b"\xff",
            b"a/\xe3\x81",
            b"\xc0\xaf",
        ];
        for p in bad {
            assert!(
                matches!(validate_path(p), Err(Error::InvalidPath(_))),
                "{p:?}"
            );
        }
        assert!(validate_path(&[b'x'; 4097]).is_err());
    }
}
