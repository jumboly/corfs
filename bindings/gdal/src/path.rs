//! Splitting what follows `/vsicorfs/` into the archive and the path inside it.
//! Pure string handling, so it is unit-tested without GDAL.

#[derive(Debug, PartialEq, Eq)]
pub struct Split<'a> {
    /// The archive as written by the user (a local path in this stage).
    pub archive: &'a str,
    /// Path inside the archive without leading or trailing `/`; `""` is the root.
    pub inner: &'a str,
}

/// Splits `<archive>/<inner path>` the way `/vsizip/` does: the archive ends at the
/// first component whose name ends with `.corfs` (ASCII case ignored, as `/vsizip/`
/// does for `.zip`), or is given explicitly in braces: `{/data/archive}/a/b.shp`.
///
/// Returns `None` when no archive can be found. Backslashes are not separators.
/// A directory whose name ends with `.corfs` in front of the archive needs braces:
/// telling it apart would need a `stat`, and this function does no I/O.
pub fn split(s: &str) -> Option<Split<'_>> {
    let (archive, rest) = if let Some(braced) = s.strip_prefix('{') {
        // Braces may nest (`{/vsicurl/{...}}` in stage 2), so match them by depth.
        let mut depth = 1usize;
        let end = braced.char_indices().find_map(|(i, c)| {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(i)
        })?;
        let rest = &braced[end + 1..];
        if !(rest.is_empty() || rest.starts_with('/')) {
            return None;
        }
        (&braced[..end], rest)
    } else {
        let mut start = 0;
        let end = loop {
            let comp_end = s[start..].find('/').map_or(s.len(), |i| start + i);
            if is_archive_name(&s[start..comp_end]) {
                break comp_end;
            }
            if comp_end == s.len() {
                return None;
            }
            start = comp_end + 1;
        };
        (&s[..end], &s[end..])
    };
    if archive.is_empty() {
        return None;
    }
    Some(Split {
        archive,
        inner: rest.trim_matches('/'),
    })
}

fn is_archive_name(component: &str) -> bool {
    const EXT: &str = ".corfs";
    let n = component.len();
    n >= EXT.len()
        && component.is_char_boundary(n - EXT.len())
        && component[n - EXT.len()..].eq_ignore_ascii_case(EXT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(s: &str) -> Option<(&str, &str)> {
        split(s).map(|x| (x.archive, x.inner))
    }

    #[test]
    fn relative_and_absolute() {
        assert_eq!(
            sp("a.corfs/dir/roads.shp"),
            Some(("a.corfs", "dir/roads.shp"))
        );
        assert_eq!(
            sp("/data/x/a.corfs/dir/roads.shp"),
            Some(("/data/x/a.corfs", "dir/roads.shp"))
        );
        assert_eq!(sp("../a.corfs/f"), Some(("../a.corfs", "f")));
    }

    #[test]
    fn archive_root() {
        assert_eq!(sp("a.corfs"), Some(("a.corfs", "")));
        assert_eq!(sp("a.corfs/"), Some(("a.corfs", "")));
        assert_eq!(sp("a.corfs//"), Some(("a.corfs", "")));
        assert_eq!(sp("/abs/a.corfs/"), Some(("/abs/a.corfs", "")));
    }

    #[test]
    fn trailing_and_doubled_slashes() {
        assert_eq!(sp("a.corfs/dir/"), Some(("a.corfs", "dir")));
        assert_eq!(sp("a.corfs//dir"), Some(("a.corfs", "dir")));
        // Inner empty components are left for the archive lookup to reject.
        assert_eq!(sp("a.corfs/d//f"), Some(("a.corfs", "d//f")));
    }

    #[test]
    fn first_corfs_component_wins() {
        assert_eq!(sp("a.corfs/b.corfs/c"), Some(("a.corfs", "b.corfs/c")));
        // `.corfs` must end the component, not merely appear in it.
        assert_eq!(
            sp("/d/v1.corfs.d/a.corfs/x"),
            Some(("/d/v1.corfs.d/a.corfs", "x"))
        );
        assert_eq!(
            sp("/d/a.corfsx/b.CORFS/x"),
            Some(("/d/a.corfsx/b.CORFS", "x"))
        );
        // A directory named like an archive is taken as the archive: braces resolve it.
        assert_eq!(
            sp("/d/old.corfs/a.corfs/x"),
            Some(("/d/old.corfs", "a.corfs/x"))
        );
        assert_eq!(
            sp("{/d/old.corfs/a.corfs}/x"),
            Some(("/d/old.corfs/a.corfs", "x"))
        );
    }

    #[test]
    fn braces() {
        assert_eq!(
            sp("{/data/archive}/a/b.shp"),
            Some(("/data/archive", "a/b.shp"))
        );
        assert_eq!(sp("{/data/archive}"), Some(("/data/archive", "")));
        assert_eq!(sp("{/data/archive}/"), Some(("/data/archive", "")));
        assert_eq!(sp("{a{b}c}/x"), Some(("a{b}c", "x")));
        assert_eq!(
            sp("{/vsicurl/http://h/a}/x"),
            Some(("/vsicurl/http://h/a", "x"))
        );
        assert_eq!(sp("{}/x"), None);
        assert_eq!(sp("{/unclosed/x"), None);
        assert_eq!(sp("{/a}b/x"), None);
    }

    #[test]
    fn no_archive() {
        assert_eq!(sp(""), None);
        assert_eq!(sp("/"), None);
        assert_eq!(sp("dir/file.shp"), None);
        assert_eq!(sp("corfs/x"), None);
        // Backslashes are not separators.
        assert_eq!(sp("C:\\d\\a.corfs\\x"), None);
        assert_eq!(sp("C:\\d\\a.corfs/x"), Some(("C:\\d\\a.corfs", "x")));
    }

    #[test]
    fn non_ascii_names() {
        assert_eq!(
            sp("データ/地図.corfs/道路.shp"),
            Some(("データ/地図.corfs", "道路.shp"))
        );
        assert_eq!(sp("あいう/x"), None);
    }
}
