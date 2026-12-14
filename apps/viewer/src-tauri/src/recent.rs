//! "Recently opened" list: a small JSON array of paths (and URLs) in the app config
//! dir. Any problem reading it yields an empty list; it is a convenience, not state to
//! defend. A URL with a query string is never added (`remote::has_query`: a presigned
//! URL's signature must not be written to disk).

use serde::Serialize;
use std::path::Path;

pub const FILE_NAME: &str = "recent.json";
pub const MAX_RECENT: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Recent {
    pub path: String,
    /// Shown greyed when false; a missing file is not an error. Always true for a URL:
    /// finding out would cost a request per entry.
    pub exists: bool,
}

fn load_paths(config_dir: &Path) -> Vec<String> {
    std::fs::read(config_dir.join(FILE_NAME))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .take(MAX_RECENT)
        .collect()
}

pub fn list(config_dir: &Path) -> Vec<Recent> {
    load_paths(config_dir)
        .into_iter()
        // An entry written by hand (or by an older version) with a query is not offered.
        .filter(|path| !(crate::remote::is_url(path) && crate::remote::has_query(path)))
        .map(|path| Recent {
            exists: crate::remote::is_url(&path) || Path::new(&path).is_file(),
            path,
        })
        .collect()
}

/// Moves `path` to the front, dropping duplicates and the oldest beyond the cap.
pub fn add(config_dir: &Path, path: &str) -> std::io::Result<()> {
    if crate::remote::is_url(path) && crate::remote::has_query(path) {
        return Ok(());
    }
    let mut paths = load_paths(config_dir);
    paths.retain(|p| p != path);
    paths.insert(0, path.to_owned());
    paths.truncate(MAX_RECENT);
    std::fs::create_dir_all(config_dir)?;
    // Write-then-rename, so a crash cannot leave a half-written list.
    let tmp = config_dir.join(format!("{FILE_NAME}.tmp"));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&paths).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, config_dir.join(FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_deduplicated_most_recent_first() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        assert!(list(&cfg).is_empty(), "no file yet");
        let real = dir.path().join("real.corfs");
        std::fs::write(&real, b"x").unwrap();
        for i in 0..15 {
            add(&cfg, &format!("/nope/{i}.corfs")).unwrap();
        }
        add(&cfg, real.to_str().unwrap()).unwrap();
        add(&cfg, "/nope/14.corfs").unwrap();
        let l = list(&cfg);
        assert_eq!(l.len(), MAX_RECENT);
        assert_eq!(l[0].path, "/nope/14.corfs");
        assert!(!l[0].exists);
        assert_eq!(l[1].path, real.to_str().unwrap());
        assert!(l[1].exists);
        assert_eq!(l.iter().filter(|r| r.path == "/nope/14.corfs").count(), 1);
    }

    #[test]
    fn urls_are_kept_but_never_with_a_query() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), "https://h/a.corfs").unwrap();
        add(dir.path(), "https://h/b.corfs?X-Amz-Signature=secret").unwrap();
        let l = list(dir.path());
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].path, "https://h/a.corfs");
        assert!(l[0].exists, "a URL is offered without checking it");
        let raw = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(!raw.contains("secret"));
        // Not even when the file was edited by hand.
        std::fs::write(
            dir.path().join(FILE_NAME),
            r#"["https://h/c.corfs?sig=1", "/a.corfs"]"#,
        )
        .unwrap();
        assert_eq!(list(dir.path()).len(), 1);
    }

    #[test]
    fn a_broken_file_is_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), b"{not json").unwrap();
        assert!(list(dir.path()).is_empty());
        add(dir.path(), "/a.corfs").unwrap();
        assert_eq!(list(dir.path()).len(), 1);
    }
}
