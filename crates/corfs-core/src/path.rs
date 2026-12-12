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

/// Terminates the (folded) name in a case-insensitive archive's keys (spec §6.4).
pub const NAME_END: u8 = 0xFE;

/// ASCII case folding of spec §6.4: `A`..=`Z` become `a`..=`z`, every other byte is
/// kept (so lengths and `/` positions never change).
pub fn fold_ascii(path: &mut [u8]) {
    path.make_ascii_lowercase();
}

/// The part of a key that follows the kind byte: the name, or in a case-insensitive
/// archive `fold(name) + 0xFE`, followed by `name` if that differs from its fold.
pub fn key_name(name: &[u8], case_insensitive: bool) -> Vec<u8> {
    let mut k = Vec::with_capacity(2 * name.len() + 1);
    push_key_name(&mut k, name, case_insensitive);
    k
}

fn push_key_name(out: &mut Vec<u8>, name: &[u8], case_insensitive: bool) {
    let start = out.len();
    out.extend_from_slice(name);
    if case_insensitive {
        fold_ascii(&mut out[start..]);
        out.push(NAME_END);
        if out[start..start + name.len()] != *name {
            out.extend_from_slice(name);
        }
    }
}

/// The stored key of `path` (spec §6.2, or §6.4 when `case_insensitive`).
///
/// `path` is not validated: path → key is injective, so an invalid path yields a key
/// that no valid archive contains and a lookup simply finds nothing.
pub fn entry_key(kind: Kind, path: &[u8], case_insensitive: bool) -> Vec<u8> {
    let mut key = Vec::new();
    entry_key_into(kind, path, case_insensitive, &mut key);
    key
}

/// [`entry_key`] written into `out` (cleared first), so that a caller producing many
/// keys can reuse one buffer.
pub fn entry_key_into(kind: Kind, path: &[u8], case_insensitive: bool, out: &mut Vec<u8>) {
    let (parent, name) = path.split_at(name_start(path));
    out.clear();
    out.reserve(path.len() + 2 + if case_insensitive { name.len() } else { 0 });
    out.extend_from_slice(parent);
    if case_insensitive {
        fold_ascii(out);
    }
    out.push(kind.byte());
    push_key_name(out, name, case_insensitive);
}

/// The search key for `path` in any spelling: its key in a case-sensitive archive;
/// `fold(path)`'s key up to and including `0xFE` in a case-insensitive one, which the
/// wanted key starts with (spec §6.4). Use it with [`find_block`](crate::find_block).
pub fn query_key(kind: Kind, path: &[u8], case_insensitive: bool) -> Vec<u8> {
    let (parent, name) = path.split_at(name_start(path));
    let mut key = Vec::with_capacity(path.len() + 2);
    key.extend_from_slice(parent);
    key.push(kind.byte());
    key.extend_from_slice(name);
    if case_insensitive {
        // The kind byte (0x00 or 0xFF) is not a letter, so folding keeps it.
        fold_ascii(&mut key);
        key.push(NAME_END);
    }
    key
}

/// The prefix shared by the keys of `dir`'s direct children of one kind:
/// `dir/` + kind byte, or just the kind byte for the root (`dir` = `""`); `dir` is
/// folded in a case-insensitive archive.
pub fn listing_prefix(kind: Kind, dir: &[u8], case_insensitive: bool) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 2);
    if !dir.is_empty() {
        p.extend_from_slice(dir);
        if case_insensitive {
            fold_ascii(&mut p);
        }
        p.push(b'/');
    }
    p.push(kind.byte());
    p
}

/// The original spelling held by a [`key_name`]: the bytes after `0xFE` if any, else
/// those before it (the whole thing in a case-sensitive archive).
pub fn name_spelling(key_name: &[u8]) -> &[u8] {
    match key_name.iter().position(|&b| b == NAME_END) {
        Some(i) if i + 1 < key_name.len() => &key_name[i + 1..],
        Some(i) => &key_name[..i],
        None => key_name,
    }
}

/// An entry key split into its parts, borrowed from the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedKey<'k> {
    pub kind: Kind,
    /// Parent prefix including its trailing `/` (`""` at the root); folded in a
    /// case-insensitive archive.
    pub parent: &'k [u8],
    /// The name as searched: folded, without `0xFE`, in a case-insensitive archive.
    pub name: &'k str,
    /// The name as originally spelled (equal to `name` in a case-sensitive archive).
    pub spelling: &'k str,
    /// Everything after the kind byte (what [`key_name`] produces).
    pub key_name: &'k [u8],
}

impl DecodedKey<'_> {
    /// The parent directory as searched (`""` at the root).
    pub fn parent_dir(&self) -> &[u8] {
        self.parent.strip_suffix(b"/").unwrap_or(self.parent)
    }
}

/// Inverse of [`entry_key`] with full validation (spec §6.2–§6.4): exactly one kind
/// byte, right after the last `/` (or first); `parent + name` a valid path; and in a
/// case-insensitive archive exactly one `0xFE`, nothing upper-case before it, and a
/// spelling (if present) of the same length that folds to the name but differs from it.
/// In a case-sensitive archive any `0xFE` fails as invalid UTF-8.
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
    let key_name = key.get(at + 1..).unwrap_or_default();
    let (name, rest) = if case_insensitive {
        let Some(end) = key_name.iter().position(|&b| b == NAME_END) else {
            return corrupt("entry key has no 0xFE name terminator");
        };
        let (name, rest) = (&key_name[..end], &key_name[end + 1..]);
        if (check_parent && parent.iter().any(u8::is_ascii_uppercase))
            || name.iter().any(u8::is_ascii_uppercase)
        {
            return corrupt("upper-case ASCII before 0xFE");
        }
        if !rest.is_empty()
            && (rest.len() != name.len() || rest == name || !rest.eq_ignore_ascii_case(name))
        {
            return corrupt("spelling after 0xFE does not match the folded name");
        }
        (name, rest)
    } else {
        (key_name, &[][..])
    };
    // `parent` ends with '/' unless empty, so the path is valid iff these parts are.
    // A second kind byte or 0xFE is a NUL or invalid UTF-8 in one of them.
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
    // A spelling differs from the valid name only in ASCII letters, so it is UTF-8 too.
    let spelling = match rest {
        [] => name,
        _ => std::str::from_utf8(rest).map_err(|_| Error::Corrupt("not UTF-8"))?,
    };
    if parent.len() + name.len() > MAX_PATH_LEN {
        return corrupt("longer than 4095 bytes");
    }
    Ok(DecodedKey {
        kind,
        parent,
        name,
        spelling,
        key_name,
    })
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
            assert_eq!(entry_key(kind, path.as_bytes(), false), key, "{path}");
            assert_eq!(query_key(kind, path.as_bytes(), false), key, "{path}");
            let d = decode_key(&key, false, b"").unwrap();
            assert_eq!(d.kind, kind);
            assert_eq!([d.parent, d.name.as_bytes()].concat(), path.as_bytes());
            assert_eq!(d.spelling, d.name);
        }
        assert_eq!(listing_prefix(Kind::File, b"", false), [0]);
        assert_eq!(listing_prefix(Kind::Dir, b"a/b", false), b"a/b/\xff");
        let p = listing_prefix(Kind::File, b"d", false);
        assert!(entry_key(Kind::File, b"d/name", false).starts_with(&p));
        // A reused buffer holds only the new key.
        let mut buf = b"leftover bytes of a longer key".to_vec();
        entry_key_into(Kind::Dir, b"a/b", false, &mut buf);
        assert_eq!(buf, b"a/\xffb");
    }

    #[test]
    fn case_insensitive_keys() {
        // The examples of spec §6.4.
        let k = entry_key(Kind::File, b"Map/ROADS.SHP", true);
        assert_eq!(k, b"map/\0roads.shp\xfeROADS.SHP");
        assert_eq!(entry_key(Kind::Dir, b"Map", true), b"\xffmap\xfeMap");
        assert_eq!(
            entry_key(Kind::File, b"map/roads.shp", true),
            b"map/\0roads.shp\xfe"
        );
        let mut buf = vec![1, 2, 3];
        entry_key_into(Kind::File, b"Map/ROADS.SHP", true, &mut buf);
        assert_eq!(buf, k);
        let q = query_key(Kind::File, b"MAP/Roads.shp", true);
        assert_eq!(q, b"map/\0roads.shp\xfe");
        assert!(k.starts_with(&q));
        assert_eq!(listing_prefix(Kind::File, b"MAP", true), b"map/\0");
        let d = decode_key(&k, true, b"").unwrap();
        assert_eq!(
            (d.kind, d.parent, d.name),
            (Kind::File, &b"map/"[..], "roads.shp")
        );
        assert_eq!(d.spelling, "ROADS.SHP");
        assert_eq!(d.key_name, b"roads.shp\xfeROADS.SHP");
        assert_eq!(name_spelling(d.key_name), b"ROADS.SHP");
        assert_eq!(name_spelling(b"roads.shp\xfe"), b"roads.shp");
        assert_eq!(name_spelling(b"plain"), b"plain");
        // Non-ASCII letters are kept as they are, so they need no spelling.
        assert_eq!(
            key_name("É".as_bytes(), true),
            ["É".as_bytes(), &[0xFE]].concat()
        );
        assert_eq!(
            key_name("Ａ".as_bytes(), true),
            ["Ａ".as_bytes(), &[0xFE]].concat()
        );
        // A name that extends another sorts before it: 'b' < 0xFE.
        assert!(key_name(b"ab", true) < key_name(b"a", true));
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
            b"\0a\xfe",   // 0xFE in a case-sensitive archive
        ] {
            assert!(
                matches!(decode_key(key, false, b""), Err(Error::Corrupt(_))),
                "{key:?}"
            );
        }
        for key in [
            &b"\0abc"[..],   // no terminator
            b"\0a\xfeb\xfe", // two terminators
            b"\0A\xfe",      // upper case before it
            b"Map/\0a\xfe",  // upper case in the parent
            b"\0ab\xfeA",    // spelling of another length
            b"\0ab\xfeab",   // spelling equal to the fold
            b"\0ab\xfeAC",   // spelling of another name
            b"\0\xfe",       // empty name
            b"\xffa\xfe/",   // '/' after the terminator
        ] {
            assert!(
                matches!(decode_key(key, true, b""), Err(Error::Corrupt(_))),
                "{key:?}"
            );
        }
        assert!(decode_key(b"\0ab\xfeAb", true, b"").is_ok());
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
        let ci = b"A/\0b\xfe";
        assert!(decode_key(ci, true, b"").is_err());
        assert!(decode_key(ci, true, b"A/").is_ok());
        assert!(decode_key(b"A/\0B\xfe", true, b"A/").is_err());
    }

    #[test]
    fn fold_is_ascii_only() {
        let mut p = "Map/ÉÀ/Ａb/ROADS.SHP/@[`{".as_bytes().to_vec();
        fold_ascii(&mut p);
        assert_eq!(p, "map/ÉÀ/Ａb/roads.shp/@[`{".as_bytes());
    }
}
