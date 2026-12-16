//! Paths and entry keys (spec §6).

use crate::{Error, Result};

/// Longest path (spec §6.1); its entry key is one byte longer.
pub const MAX_PATH_LEN: usize = 4095;

/// The two kinds of index entry (spec §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Dir,
}

impl Kind {
    /// The byte between the parent prefix and the name in an entry key.
    pub const fn byte(self) -> u8 {
        match self {
            Kind::File => 0x00,
            Kind::Dir => 0xFF,
        }
    }
}

/// Checks one path against spec §6.1. Set-level rules (§6.3) need the whole index and
/// are the writer's and `verify`'s job.
pub fn validate_path(path: &[u8]) -> Result<()> {
    if path.is_empty() {
        return Err(Error::InvalidPath("empty"));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(Error::InvalidPath("longer than 4095 bytes"));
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

/// Checks one path component (a name, without `/`) against spec §6.1: what
/// [`validate_path`] checks for a path of one component, in one pass over the bytes.
/// Returns the name as text.
pub fn validate_name(name: &[u8]) -> Result<&str> {
    if name.is_empty() {
        return Err(Error::InvalidPath("empty"));
    }
    if name.len() > MAX_PATH_LEN {
        return Err(Error::InvalidPath("longer than 4095 bytes"));
    }
    let s = std::str::from_utf8(name).map_err(|_| Error::InvalidPath("not UTF-8"))?;
    match name.iter().find(|&&b| b == 0 || b == b'/') {
        Some(0) => Err(Error::InvalidPath("contains NUL")),
        Some(_) => Err(Error::InvalidPath("contains '/'")),
        None if s == "." || s == ".." => Err(Error::InvalidPath("'.' or '..' component")),
        None => Ok(s),
    }
}

/// ASCII case folding of spec §6.4: `A`..=`Z` become `a`..=`z`, every other byte is
/// kept (so lengths, `/` positions and UTF-8 validity never change). A case-insensitive
/// archive stores folded paths, and its reader folds the paths it is given.
pub fn fold_ascii(path: &mut [u8]) {
    path.make_ascii_lowercase();
}

/// The stored key of `path` (spec §6.2). In a case-insensitive archive `path` must be
/// folded first ([`fold_ascii`]): the keys are those of folded paths (spec §6.4).
///
/// `path` is not validated: path → key is injective, so an invalid path yields a key
/// that no valid archive contains and a lookup simply finds nothing.
pub fn entry_key(kind: Kind, path: &[u8]) -> Vec<u8> {
    let mut key = Vec::new();
    entry_key_into(kind, path, &mut key);
    key
}

/// [`entry_key`] written into `out` (cleared first), so that a caller producing many
/// keys can reuse one buffer.
pub fn entry_key_into(kind: Kind, path: &[u8], out: &mut Vec<u8>) {
    let (parent, name) = path.split_at(name_start(path));
    out.clear();
    out.reserve(path.len() + 1);
    out.extend_from_slice(parent);
    out.push(kind.byte());
    out.extend_from_slice(name);
}

/// The prefix shared by the keys of `dir`'s direct children of one kind:
/// `dir/` + kind byte, or just the kind byte for the root (`dir` = `""`). As for
/// [`entry_key`], `dir` must be folded first in a case-insensitive archive.
pub fn listing_prefix(kind: Kind, dir: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 2);
    if !dir.is_empty() {
        p.extend_from_slice(dir);
        p.push(b'/');
    }
    p.push(kind.byte());
    p
}

/// An entry key split into its parts, borrowed from the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedKey<'k> {
    pub kind: Kind,
    /// Parent prefix including its trailing `/` (`""` at the root).
    pub parent: &'k [u8],
    pub name: &'k str,
}

impl DecodedKey<'_> {
    /// The parent directory (`""` at the root).
    pub fn parent_dir(&self) -> &[u8] {
        self.parent.strip_suffix(b"/").unwrap_or(self.parent)
    }
}

/// Inverse of [`entry_key`] with full validation (spec §6.2–§6.4): exactly one kind
/// byte, right after the last `/` (or first); `parent + name` a valid path; and in a
/// case-insensitive archive no upper-case ASCII anywhere (its paths are stored folded).
///
/// `checked_parent` is a parent prefix (with its trailing `/`) that an earlier call with
/// the same `case_insensitive` accepted, typically the previous key's: a key with that
/// parent is not checked again for it, which in a scan of sorted keys is most of the
/// work. `&[]` checks everything (the root's empty parent needs no check).
pub fn decode_key<'k>(
    key: &'k [u8],
    case_insensitive: bool,
    checked_parent: &[u8],
) -> Result<DecodedKey<'k>> {
    let corrupt = |why| Err(Error::Corrupt(why));
    let at = name_start(key);
    let kind = match key.get(at) {
        Some(0x00) => Kind::File,
        Some(0xFF) => Kind::Dir,
        _ => return corrupt("entry key has no kind byte after its last '/'"),
    };
    let parent = &key[..at];
    let check_parent = parent != checked_parent;
    let name = key.get(at + 1..).unwrap_or_default();
    // Only `verify` and full scans decode keys; a lookup folds its query and so never
    // matches such a key, which is why the ordinary reader need not look.
    if case_insensitive
        && ((check_parent && parent.iter().any(u8::is_ascii_uppercase))
            || name.iter().any(u8::is_ascii_uppercase))
    {
        return corrupt("upper-case ASCII in a case-insensitive archive");
    }
    // `parent` ends with '/' unless empty, so the path is valid iff these parts are.
    // A second kind byte is a NUL or invalid UTF-8 in one of them.
    let invalid = |e| match e {
        Error::InvalidPath(why) => Error::Corrupt(why),
        e => e,
    };
    if check_parent {
        if let Some(dir) = parent.strip_suffix(b"/") {
            validate_path(dir).map_err(invalid)?;
        }
    }
    // The name holds no '/': it follows the last one.
    let name = validate_name(name).map_err(invalid)?;
    if parent.len() + name.len() > MAX_PATH_LEN {
        return corrupt("longer than 4095 bytes");
    }
    Ok(DecodedKey { kind, parent, name })
}

/// Index of the first byte of the last component.
fn name_start(path: &[u8]) -> usize {
    path.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1)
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
        assert_eq!(validate_path(&[b'x'; 4095]), Ok(()));
        // 4095 bytes made of 3-byte characters.
        let jp = "あ".repeat(1365);
        assert_eq!(jp.len(), 4095);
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
        assert!(validate_path(&[b'x'; 4096]).is_err());
    }

    #[test]
    fn keys_round_trip() {
        for (kind, path, key) in [
            (Kind::File, "a/b/c.png", b"a/b/\0c.png".to_vec()),
            (Kind::Dir, "a/b", b"a/\xffb".to_vec()),
            (Kind::File, "x", b"\0x".to_vec()),
            (Kind::Dir, "日本", [&[0xFF][..], "日本".as_bytes()].concat()),
        ] {
            assert_eq!(entry_key(kind, path.as_bytes()), key, "{path}");
            for ci in [false, true] {
                let d = decode_key(&key, ci, b"").unwrap();
                assert_eq!(d.kind, kind);
                assert_eq!([d.parent, d.name.as_bytes()].concat(), path.as_bytes());
            }
        }
        assert_eq!(listing_prefix(Kind::File, b""), [0]);
        assert_eq!(listing_prefix(Kind::Dir, b"a/b"), b"a/b/\xff");
        let p = listing_prefix(Kind::File, b"d");
        assert!(entry_key(Kind::File, b"d/name").starts_with(&p));
        // A reused buffer holds only the new key.
        let mut buf = b"leftover bytes of a longer key".to_vec();
        entry_key_into(Kind::Dir, b"a/b", &mut buf);
        assert_eq!(buf, b"a/\xffb");
    }

    #[test]
    fn decode_rejects_malformed_keys() {
        for key in [
            &b"abc"[..],  // no kind byte
            b"",          // empty
            b"\0",        // empty name
            b"\0\0abc",   // two kind bytes
            b"a\0b/\0c",  // kind byte in the parent
            b"x\0y",      // kind byte not after the last '/'
            b"\0a\xffb",  // 0xFF inside a name
            b"a/\xff",    // directory without a name
            b"../\0evil", // invalid path
            b"/\0abs",    // empty component
            b"a//\0b",    // empty component
            b"a/./\0b",   // '.' component
            b"\0a\xfe",   // 0xFE (the old name terminator) is not UTF-8
        ] {
            for ci in [false, true] {
                assert!(
                    matches!(decode_key(key, ci, b""), Err(Error::Corrupt(_))),
                    "{key:?}"
                );
            }
        }
        // Upper-case ASCII is only wrong in a case-insensitive archive, in the parent
        // or the name; other letters (non-ASCII) are fine either way.
        for key in [&b"\0A"[..], b"Map/\0a", b"a/\xffB"] {
            assert!(decode_key(key, false, b"").is_ok(), "{key:?}");
            assert!(
                matches!(decode_key(key, true, b""), Err(Error::Corrupt(_))),
                "{key:?}"
            );
        }
        for name in ["É", "Ａ"] {
            let key = entry_key(Kind::File, name.as_bytes());
            assert_eq!(decode_key(&key, true, b"").unwrap().name, name);
        }
        let long = [&[0u8][..], &[b'x'; 4095]].concat();
        assert_eq!(decode_key(&long, false, b"").unwrap().kind, Kind::File);
        let too_long = [&[0u8][..], &[b'x'; 4096]].concat();
        assert!(decode_key(&too_long, false, b"").is_err());
    }

    /// `validate_name` is `validate_path` for one component.
    #[test]
    fn names_follow_path_rules() {
        let cases: &[&[u8]] = &[
            b"a",
            b"...",
            b"..x",
            "日本語".as_bytes(),
            b"",
            b".",
            b"..",
            b"a\0",
            b"\xff",
            b"\xe3\x81",
            b"\xc0\xaf",
        ];
        for n in cases {
            assert_eq!(validate_name(n).is_ok(), validate_path(n).is_ok(), "{n:?}");
        }
        assert_eq!(validate_name(&[b'x'; 4095]).map(str::len), Ok(4095));
        assert!(validate_name(&[b'x'; 4096]).is_err());
        assert!(validate_name(b"a/b").is_err());
        assert_eq!(validate_name("é".as_bytes()), Ok("é"));
    }

    /// Only a parent equal to `checked_parent` skips its checks; the name never does.
    #[test]
    fn decode_skips_only_the_checked_parent() {
        let key = b"a//\0b";
        assert!(decode_key(key, false, b"").is_err());
        assert!(decode_key(key, false, b"a/").is_err());
        assert_eq!(decode_key(key, false, b"a//").unwrap().name, "b");
        assert!(decode_key(b"a/\0..", false, b"a/").is_err());
        assert!(decode_key(b"a/\0b\0", false, b"a/").is_err());
        let ci = b"A/\0b";
        assert!(decode_key(ci, true, b"").is_err());
        assert!(decode_key(ci, true, b"A/").is_ok());
        assert!(decode_key(b"A/\0B", true, b"A/").is_err());
    }

    #[test]
    fn fold_is_ascii_only() {
        let mut p = "Map/ÉÀ/Ａb/ROADS.SHP/@[`{".as_bytes().to_vec();
        fold_ascii(&mut p);
        assert_eq!(p, "map/ÉÀ/Ａb/roads.shp/@[`{".as_bytes());
    }
}
