//! Name search (docs/viewer-plan.md §3 "検索"): a scan of `Archive::entries_in(scope)`
//! that matches the last path component of every file and folder.
//!
//! Matching rules:
//! - Case-insensitive, per Unicode scalar: ASCII letters are lowercased, and any other
//!   character whose Unicode lowercase is a single character is replaced by it (simple
//!   lowercase: `Ä`→`ä`, `Σ`→`σ`; `İ`, whose lowercase is two characters, stays as is).
//!   No normalization (NFC/NFD) and no full case folding (`ß` does not match `ss`).
//! - Without `*` or `?` the pattern is a substring of the name.
//! - With either, it is a glob over the whole name: `*` is any run of characters
//!   (including none), `?` exactly one character (a Unicode scalar, not a byte).
//!   There is no escape and no character class.
//!
//! The matcher splits the glob at `*` and places the pieces greedily, leftmost first
//! (the first piece at the start, the last at the end). For `*` and `?` alone that is
//! exact, and it never backtracks across stars, so a pattern like `*a*a*a…b` costs at
//! most |name| × |piece| comparisons per piece instead of exploding.

use crate::error::AppResult;
use crate::listing::{self, Kind};
use corfs::{Archive, Entry};
use serde::Serialize;
use std::ops::ControlFlow;

/// Results shown at most; the scan stops once one more is found.
pub const CAP: usize = 10_000;
/// Longer patterns are cut (in characters): no real name is longer, and it bounds the
/// matcher's work per name.
pub const MAX_PATTERN: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hit {
    /// Full archive path, as stored.
    pub path: String,
    pub kind: Kind,
    pub len: Option<u64>,
}

pub fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

#[derive(Debug, Clone)]
pub struct Matcher {
    /// The pattern (folded) split at `*`. A substring pattern `p` is held as `*p*`.
    pieces: Vec<Vec<char>>,
    /// Whether there was any `*` (else the single piece must cover the whole name).
    star: bool,
}

impl Matcher {
    pub fn new(pattern: &str) -> Matcher {
        let p: Vec<char> = pattern.chars().take(MAX_PATTERN).map(fold_char).collect();
        if !p.contains(&'*') && !p.contains(&'?') {
            return Matcher {
                pieces: vec![Vec::new(), p, Vec::new()],
                star: true,
            };
        }
        let pieces: Vec<Vec<char>> = p.split(|&c| c == '*').map(<[char]>::to_vec).collect();
        Matcher {
            star: pieces.len() > 1,
            pieces,
        }
    }

    /// Whether `name` matches; `buf` is scratch space reused across calls.
    pub fn matches(&self, name: &str, buf: &mut Vec<char>) -> bool {
        buf.clear();
        buf.extend(name.chars().map(fold_char));
        let n: &[char] = buf;
        let (first, rest) = self.pieces.split_first().expect("at least one piece");
        if !self.star {
            return n.len() == first.len() && piece_at(first, n);
        }
        let Some((last, middle)) = rest.split_last() else {
            unreachable!("a star gives two pieces")
        };
        if n.len() < first.len() + last.len()
            || !piece_at(first, n)
            || !piece_at(last, &n[n.len() - last.len()..])
        {
            return false;
        }
        // The middle pieces go, leftmost first, between the first and the last.
        let end = n.len() - last.len();
        let mut pos = first.len();
        for p in middle {
            match find(p, &n[pos..end]) {
                Some(i) => pos += i + p.len(),
                None => return false,
            }
        }
        true
    }
}

/// Whether `p` matches at the start of `s` (`s` at least as long as `p`).
fn piece_at(p: &[char], s: &[char]) -> bool {
    p.len() <= s.len() && p.iter().zip(s).all(|(a, b)| *a == '?' || a == b)
}

fn find(p: &[char], s: &[char]) -> Option<usize> {
    if p.len() > s.len() {
        return None;
    }
    (0..=s.len() - p.len()).find(|&i| piece_at(p, &s[i..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScanEnd {
    /// Results handed out (at most `CAP`).
    pub hits: usize,
    /// Whether there are more than `CAP` (the scan stopped at the first one beyond).
    pub more: bool,
    /// Entries looked at.
    pub scanned: u64,
}

/// Scans the subtree `scope` (`""` = the whole archive), handing every matching entry
/// to `hit` until `cap` are found, and calling `tick` after every entry; `tick` breaking
/// stops the scan with a `Cancelled` error.
pub fn scan(
    a: &Archive,
    scope: &str,
    m: &Matcher,
    cap: usize,
    mut hit: impl FnMut(Hit),
    mut tick: impl FnMut(u64, &str) -> ControlFlow<()>,
) -> AppResult<ScanEnd> {
    listing::check_path(scope)?;
    listing::dir_check(a.stat(scope)?, scope)?;
    let mut entries = a.entries_in(scope)?;
    let mut buf = Vec::new();
    let mut end = ScanEnd {
        hits: 0,
        more: false,
        scanned: 0,
    };
    while let Some(e) = entries.next()? {
        let (path, kind, len) = match e {
            Entry::File { path, data, .. } => (path, Kind::File, Some(data.len() as u64)),
            Entry::Dir { path } => (path, Kind::Dir, None),
        };
        end.scanned += 1;
        let name = path.rsplit('/').next().unwrap_or(path);
        if m.matches(name, &mut buf) {
            if end.hits == cap {
                end.more = true;
                break;
            }
            end.hits += 1;
            hit(Hit {
                path: path.to_owned(),
                kind,
                len,
            });
        }
        if tick(end.scanned, path).is_break() {
            return Err(crate::error::AppError::new(
                crate::error::ErrorKind::Cancelled,
                "cancelled",
            ));
        }
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_entries;
    use std::time::{Duration, Instant};

    fn m(p: &str, name: &str) -> bool {
        Matcher::new(p).matches(name, &mut Vec::new())
    }

    #[test]
    fn substring_and_case() {
        assert!(m("map", "Roadmap.TXT"));
        assert!(m("MAP", "roadmap.txt"));
        assert!(m("", "anything"), "the empty pattern matches every name");
        assert!(m("", ""));
        assert!(!m("maps", "map"));
        assert!(m("東京", "東京都.json"));
        assert!(!m("大阪", "東京都.json"));
        // Unicode simple lowercase, both ways.
        assert!(m("ärger", "ÄRGER.txt"));
        assert!(m("ΣΟΦΊΑ", "σοφία"));
        // No full folding or normalization.
        assert!(!m("ss", "Straße"));
        assert!(!m("é", "e\u{301}"));
    }

    #[test]
    fn globs_are_anchored_whole_names() {
        assert!(m("*.shp", "roads.shp"));
        assert!(m("*.SHP", "roads.shp"));
        assert!(!m("*.shp", "roads.shp.xml"));
        assert!(m("tile_??.png", "tile_07.png"));
        assert!(!m("tile_??.png", "tile_7.png"));
        assert!(!m("tile_??.png", "tile_007.png"));
        assert!(m("*", ""));
        assert!(m("*", "x"));
        assert!(m("**", "abc"));
        assert!(m("a**c", "ac"));
        assert!(m("a***b**c", "a-b-c"));
        assert!(!m("a*b*c", "acb"));
        assert!(m("?", "x"));
        assert!(!m("?", ""));
        assert!(!m("?", "xy"));
        assert!(m("a*", "a"));
        assert!(m("*a", "a"));
        assert!(
            !m("ab*ba", "aba"),
            "the first and last piece must not overlap"
        );
        assert!(m("ab*ba", "abba"));
        assert!(m("*ab*", "xxabyy"));
    }

    #[test]
    fn question_mark_is_one_character_not_one_byte() {
        assert!(m("?.txt", "東.txt"));
        assert!(m("??.txt", "東京.txt"));
        assert!(!m("?.txt", "東京.txt"));
        assert!(m("地図?", "地図😀"), "astral characters are one scalar too");
        assert!(m("?*", "é"));
        assert!(m("*都*", "東京都.json"));
    }

    #[test]
    fn very_long_names_and_pathological_patterns_are_fast() {
        let long = "a".repeat(4000);
        assert!(m("a", &long));
        assert!(m("*a", &long));
        let mut worst = "*a".repeat(500);
        worst.push_str("*b");
        let start = Instant::now();
        for _ in 0..20 {
            assert!(!m(&worst, &long));
            assert!(!m(&format!("{}b*", "a".repeat(300)), &long));
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
        // Patterns beyond the cap are cut, not rejected.
        assert!(m(&"?".repeat(MAX_PATTERN + 10), &"x".repeat(MAX_PATTERN)));
    }

    fn names() -> Vec<String> {
        let mut files = Vec::new();
        for d in ["", "Roads", "roads/sub", "地図/東京", "deep/a/b/c"] {
            for f in [
                "README.md",
                "readme.txt",
                "tile_01.png",
                "tile_1.png",
                "Map.SHP",
                "東京都.json",
            ] {
                files.push(if d.is_empty() {
                    f.to_owned()
                } else {
                    format!("{d}/{f}")
                });
            }
        }
        files
    }

    /// The scan against a model that walks every path by hand.
    #[test]
    fn scan_matches_a_naive_model_in_both_case_modes() {
        let dir = tempfile::tempdir().unwrap();
        // Case-sensitive archive: `Roads` and `roads` are different folders.
        let files = names();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        for (ci, name) in [(false, "cs.corfs"), (true, "ci.corfs")] {
            let refs: Vec<&str> = if ci {
                // A case-insensitive archive cannot hold both spellings.
                refs.iter()
                    .copied()
                    .filter(|p| !p.starts_with("roads/"))
                    .collect()
            } else {
                refs.clone()
            };
            let p = write_entries(dir.path(), name, &refs, &["empty", "地図/空"], ci, 128);
            let a = Archive::open_mapped(&p).unwrap();
            assert!(
                a.block_count().unwrap_or_default() > 3,
                "several index blocks"
            );
            for (scope, pattern) in [
                ("", "readme"),
                ("", "*.png"),
                ("", "tile_??.png"),
                ("", "ROADS"),
                ("", "*"),
                ("", "東京"),
                ("", "空"),
                ("Roads", "*"),
                ("地図", "???.json"),
                ("deep/a", "map"),
            ] {
                let matcher = Matcher::new(pattern);
                let mut got = Vec::new();
                scan(
                    &a,
                    scope,
                    &matcher,
                    CAP,
                    |h| got.push(h.path),
                    |_, _| ControlFlow::Continue(()),
                )
                .unwrap();
                // Model: every path and every ancestor folder, filtered by hand.
                let mut all: Vec<String> = Vec::new();
                for f in refs
                    .iter()
                    .map(|s| s.to_string())
                    .chain(["empty", "地図/空"].iter().map(|s| s.to_string()))
                {
                    let parts: Vec<&str> = f.split('/').collect();
                    for i in 1..=parts.len() {
                        all.push(parts[..i].join("/"));
                    }
                }
                all.sort();
                all.dedup();
                let in_scope = |p: &str| {
                    let fold = |s: &str| {
                        if ci {
                            s.to_ascii_lowercase()
                        } else {
                            s.to_owned()
                        }
                    };
                    scope.is_empty() || fold(p).starts_with(&format!("{}/", fold(scope)))
                };
                let mut want: Vec<String> = all
                    .into_iter()
                    .filter(|p| in_scope(p))
                    .filter(|p| matcher.matches(p.rsplit('/').next().unwrap(), &mut Vec::new()))
                    .collect();
                want.sort();
                got.sort();
                assert_eq!(got, want, "{name} {scope:?} {pattern:?}");
                assert!(
                    !got.is_empty(),
                    "{name} {scope:?} {pattern:?} finds something"
                );
            }
        }
    }

    #[test]
    fn scope_errors_cap_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..50).map(|i| format!("d/f{i:02}.txt")).collect();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let p = write_entries(dir.path(), "a.corfs", &refs, &[], false, 128);
        let a = Archive::open_mapped(&p).unwrap();
        let go = |_: u64, _: &str| ControlFlow::Continue(());
        let all = Matcher::new("*.txt");
        assert_eq!(
            scan(&a, "nope", &all, CAP, |_| {}, go).unwrap_err().kind,
            crate::error::ErrorKind::NotFound
        );
        assert_eq!(
            scan(&a, "d/f00.txt", &all, CAP, |_| {}, go)
                .unwrap_err()
                .kind,
            crate::error::ErrorKind::NotADirectory
        );
        assert_eq!(
            scan(&a, "../d", &all, CAP, |_| {}, go).unwrap_err().kind,
            crate::error::ErrorKind::InvalidPath
        );
        // Cap: exactly 10 handed out, "more", and the scan stopped at the 11th match.
        let mut n = 0;
        let end = scan(&a, "", &all, 10, |_| n += 1, go).unwrap();
        assert_eq!((n, end.hits, end.more), (10, 10, true));
        assert_eq!(end.scanned, 11, "stopped early, did not count the rest");
        let end = scan(&a, "d", &all, 50, |_| {}, go).unwrap();
        assert_eq!((end.hits, end.more), (50, false));
        // Cancel after 5 entries.
        let e = scan(
            &a,
            "",
            &all,
            CAP,
            |_| {},
            |n, _| {
                if n >= 5 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(e.kind, crate::error::ErrorKind::Cancelled);
    }
}
