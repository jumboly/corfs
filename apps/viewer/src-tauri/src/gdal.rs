//! The GDAL form of a path, `/vsicorfs/<archive>/<path inside>`, for "copy path".
//!
//! Mirrors the splitting rules of the GDAL plugin as documented in
//! `bindings/gdal/README.md` ("パス"); no code is shared, the app does not depend on
//! the plugin. GDAL takes the archive to end at the first path component whose name
//! ends with `.corfs` (ASCII case ignored), unless the archive is given in braces,
//! `{…}`, whose content is used verbatim (nested braces are matched by depth).

/// The prefix for every path of the archive at `archive` (a local file path):
/// `/vsicorfs/<archive>` or `/vsicorfs/{<archive>}`. A path inside is appended as
/// `/<inner>`. `None` when no form can name the archive (braces needed, but the path's
/// own braces are unbalanced, so the closing one cannot be found).
pub fn prefix(archive: &str) -> Option<String> {
    // GDAL wants `/` separators; on Windows `\` cannot be part of a file name, so
    // turning it into `/` only changes spelling. Elsewhere `\` is an ordinary character.
    let archive = if cfg!(windows) {
        archive.replace('\\', "/")
    } else {
        archive.to_owned()
    };
    if archive.is_empty() {
        return None;
    }
    if !needs_braces(&archive) {
        return Some(format!("/vsicorfs/{archive}"));
    }
    balanced(&archive).then(|| format!("/vsicorfs/{{{archive}}}"))
}

/// The unbraced form works only if the first component that GDAL takes for an archive
/// is the last one, and the text does not start with `{` (it would read as braces).
fn needs_braces(archive: &str) -> bool {
    if archive.starts_with('{') {
        return true;
    }
    let comps: Vec<&str> = archive.split('/').collect();
    match comps.iter().position(|c| is_archive_name(c)) {
        Some(i) => i + 1 != comps.len(),
        None => true,
    }
}

fn is_archive_name(component: &str) -> bool {
    const EXT: &str = ".corfs";
    let n = component.len();
    n >= EXT.len()
        && component.is_char_boundary(n - EXT.len())
        && component[n - EXT.len()..].eq_ignore_ascii_case(EXT)
}

/// Inside braces the plugin matches `{` and `}` by depth, so the content must never
/// close more than it opened and must end balanced.
fn balanced(s: &str) -> bool {
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '{' => depth += 1,
            '}' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => {}
        }
    }
    depth == 0
}

/// The full GDAL path of `inner` (`""` is the root) in the archive at `archive`. The UI
/// does the same with `ArchiveInfo::gdal_prefix`; this states it for the tests.
#[cfg(test)]
pub fn path(archive: &str, inner: &str) -> Option<String> {
    let p = prefix(archive)?;
    Some(if inner.is_empty() {
        p
    } else {
        format!("{p}/{inner}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_archive_names() {
        assert_eq!(
            path("/data/dataset.corfs", "map/roads.shp").as_deref(),
            Some("/vsicorfs//data/dataset.corfs/map/roads.shp")
        );
        assert_eq!(
            path("rel/a.CORFS", "x").as_deref(),
            Some("/vsicorfs/rel/a.CORFS/x")
        );
        assert_eq!(
            path("/d/a.corfs", "").as_deref(),
            Some("/vsicorfs//d/a.corfs")
        );
        // Spaces, Japanese and `%` need nothing (GDAL takes the text as is).
        assert_eq!(
            path("/ユーザー/my data/地図 100%.corfs", "東京/a b.tif").as_deref(),
            Some("/vsicorfs//ユーザー/my data/地図 100%.corfs/東京/a b.tif")
        );
    }

    #[test]
    fn braces_when_the_name_does_not_end_the_archive() {
        // No extension.
        assert_eq!(
            path("/data/archive", "dem/t.tif").as_deref(),
            Some("/vsicorfs/{/data/archive}/dem/t.tif")
        );
        // A directory named like an archive in front of it.
        assert_eq!(
            path("/data/old.corfs/new.corfs", "a").as_deref(),
            Some("/vsicorfs/{/data/old.corfs/new.corfs}/a")
        );
        // Starts with a brace.
        assert_eq!(
            path("{x}/a.corfs", "a").as_deref(),
            Some("/vsicorfs/{{x}/a.corfs}/a")
        );
        // `.corfs` only part of the name.
        assert_eq!(
            path("/d/a.corfs.bak", "").as_deref(),
            Some("/vsicorfs/{/d/a.corfs.bak}")
        );
        // Balanced braces inside are fine; unbalanced ones cannot be expressed.
        assert_eq!(
            path("/d/{a}b", "x").as_deref(),
            Some("/vsicorfs/{/d/{a}b}/x")
        );
        assert_eq!(path("/d/a}b", "x"), None);
        assert_eq!(path("/d/a{b", "x"), None);
        assert_eq!(path("", "x"), None);
        // Unbalanced braces do not matter when no braces are needed.
        assert_eq!(
            path("/d/a}b.corfs", "x").as_deref(),
            Some("/vsicorfs//d/a}b.corfs/x")
        );
    }

    /// The plugin's documented examples, read back the way it splits paths
    /// (bindings/gdal/README.md, "パス").
    #[test]
    fn round_trips_through_the_documented_split() {
        fn split(s: &str) -> Option<(&str, &str)> {
            let s = s.strip_prefix("/vsicorfs/")?;
            if let Some(b) = s.strip_prefix('{') {
                let mut depth = 1usize;
                let end = b.char_indices().find_map(|(i, c)| {
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(i)
                })?;
                return Some((&b[..end], b[end + 1..].trim_matches('/')));
            }
            let mut start = 0;
            loop {
                let end = s[start..].find('/').map_or(s.len(), |i| start + i);
                if is_archive_name(&s[start..end]) {
                    return Some((&s[..end], s[end..].trim_matches('/')));
                }
                if end == s.len() {
                    return None;
                }
                start = end + 1;
            }
        }
        for archive in [
            "/data/a.corfs",
            "a.corfs",
            "/data/archive",
            "/x.corfs/y.corfs",
            "/d/{a}b",
            "{x}/a.corfs",
            "/d/a.corfs.bak",
            "/space dir/日本.corfs",
        ] {
            for inner in ["", "f", "d/e/f.tif", "x.corfs/y"] {
                let p = path(archive, inner).unwrap();
                assert_eq!(split(&p), Some((archive, inner)), "{p}");
            }
        }
    }
}
