//! What the viewer remembers between launches: pane sizes and visibility, and where the
//! user was (archive, directory, selection). One small JSON file next to `recent.json`.
//!
//! Like the recent list, this is a convenience, not state to defend: a missing,
//! unreadable or partly wrong file gives defaults for whatever could not be read, and
//! the app starts normally. Writes are debounced by the UI; here they are atomic
//! (write, then rename), so a crash leaves the old file or the new one.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub const FILE_NAME: &str = "settings.json";

/// Pane sizes in CSS pixels. Pixels rather than proportions: the tree and the details
/// pane are sized for their content (names, labels), which does not grow with the
/// window, and keeping them fixed lets the list take every pixel a window resize adds,
/// as in Finder. When the window shrinks the UI shrinks them below these values (down
/// to their minimum, then hides them for as long as the window is that small) without
/// changing what is stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Layout {
    pub tree_width: f64,
    pub preview_height: f64,
    pub details_width: f64,
    pub tree_hidden: bool,
    pub preview_hidden: bool,
    pub details_hidden: bool,
    /// The archive information block under the tree.
    pub info_open: bool,
}

impl Default for Layout {
    fn default() -> Self {
        // Mirrored in the UI (`src/lib/layout.ts`), which also needs them for "reset".
        Layout {
            tree_width: 264.0,
            preview_height: 300.0,
            details_width: 272.0,
            tree_hidden: false,
            preview_hidden: false,
            details_hidden: false,
            info_open: false,
        }
    }
}

/// Where the user was, to reopen at the next launch. `path` may be a URL, but never
/// one with a query string (dropped by `sanitize`: see `remote::has_query`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub path: String,
    /// The archive file's identity when it was open (`registry::fingerprint`); a
    /// different file at the same path is not reopened.
    pub fingerprint: String,
    pub dir: String,
    #[serde(default)]
    pub select: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub layout: Layout,
    #[serde(default)]
    pub session: Option<Session>,
}

/// Largest sane pane size; anything else in the file is replaced by the default.
const MAX_SIZE: f64 = 100_000.0;

impl Settings {
    /// Each part is read on its own, so a broken session does not cost the layout.
    fn from_value(v: &Value) -> Settings {
        let layout: Layout = v
            .get("layout")
            .and_then(|l| serde_json::from_value(l.clone()).ok())
            .unwrap_or_default();
        let session = v
            .get("session")
            .and_then(|s| serde_json::from_value(s.clone()).ok());
        let mut s = Settings { layout, session };
        s.sanitize();
        s
    }

    fn sanitize(&mut self) {
        let d = Layout::default();
        let fix = |x: &mut f64, def: f64| {
            if !x.is_finite() || *x < 0.0 || *x > MAX_SIZE {
                *x = def;
            }
        };
        fix(&mut self.layout.tree_width, d.tree_width);
        fix(&mut self.layout.preview_height, d.preview_height);
        fix(&mut self.layout.details_width, d.details_width);
        if self
            .session
            .as_ref()
            .is_some_and(|s| crate::remote::is_url(&s.path) && crate::remote::has_query(&s.path))
        {
            self.session = None;
        }
    }
}

pub fn load(config_dir: &Path) -> Settings {
    std::fs::read(config_dir.join(FILE_NAME))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|v| Settings::from_value(&v))
        .unwrap_or_default()
}

pub fn save(config_dir: &Path, settings: &Settings) -> std::io::Result<()> {
    let mut s = settings.clone();
    s.sanitize();
    let bytes = serde_json::to_vec_pretty(&s).map_err(std::io::Error::other)?;
    write_atomic(config_dir, FILE_NAME, &bytes)
}

/// Write-then-rename in `dir`, so a crash cannot leave a half-written file.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            path: "/data/a.corfs".into(),
            fingerprint: "10:20".into(),
            dir: "地図/東京".into(),
            select: Some("a.txt".into()),
        }
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        assert_eq!(load(&cfg), Settings::default(), "missing file");
        let s = Settings {
            layout: Layout {
                tree_width: 300.5,
                preview_height: 120.0,
                details_width: 0.0,
                tree_hidden: true,
                preview_hidden: false,
                details_hidden: true,
                info_open: true,
            },
            session: Some(session()),
        };
        save(&cfg, &s).unwrap();
        assert_eq!(load(&cfg), s);
        assert!(!cfg.join("settings.json.tmp").exists());
        // Overwrite, and clear the session.
        let s2 = Settings {
            session: None,
            ..s.clone()
        };
        save(&cfg, &s2).unwrap();
        assert_eq!(load(&cfg), s2);
    }

    #[test]
    fn a_url_with_a_query_is_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings {
            session: Some(Session {
                path: "https://h/a.corfs".into(),
                ..session()
            }),
            ..Settings::default()
        };
        save(dir.path(), &s).unwrap();
        assert_eq!(load(dir.path()), s, "a plain URL is kept");
        s.session.as_mut().unwrap().path = "https://h/a.corfs?X-Amz-Signature=secret".into();
        save(dir.path(), &s).unwrap();
        let raw = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(!raw.contains("secret"), "{raw}");
        assert_eq!(load(dir.path()).session, None);
    }

    #[test]
    fn corrupt_or_partial_files_give_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME);
        for junk in [&b"{not json"[..], b"", b"[]", b"null", b"42", b"\xff\xfe"] {
            std::fs::write(&p, junk).unwrap();
            assert_eq!(load(dir.path()), Settings::default(), "{junk:?}");
        }
        // A broken layout keeps the session, and the other way round.
        std::fs::write(
            &p,
            r#"{"layout": "wide", "session": {"path": "/a.corfs", "fingerprint": "1:2", "dir": ""}}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!(s.layout, Layout::default());
        assert_eq!(s.session.unwrap().path, "/a.corfs");
        std::fs::write(
            &p,
            r#"{"layout": {"treeWidth": 200}, "session": {"path": 3}}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!(s.layout.tree_width, 200.0);
        assert_eq!(
            s.layout.details_width,
            Layout::default().details_width,
            "missing field"
        );
        assert_eq!(s.session, None);
        // Out-of-range sizes.
        std::fs::write(
            &p,
            r#"{"layout": {"treeWidth": -5, "previewHeight": 1e308, "detailsWidth": 123}}"#,
        )
        .unwrap();
        let s = load(dir.path());
        assert_eq!(s.layout.tree_width, 264.0);
        assert_eq!(s.layout.preview_height, 300.0);
        assert_eq!(s.layout.details_width, 123.0);
        // Unknown fields (a newer version) are ignored.
        std::fs::write(
            &p,
            r#"{"layout": {"treeWidth": 222, "future": 1}, "x": []}"#,
        )
        .unwrap();
        assert_eq!(load(dir.path()).layout.tree_width, 222.0);
    }
}
