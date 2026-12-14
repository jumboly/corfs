//! Paths the user chose in a native dialog (or dropped onto the window), held on the
//! Rust side. The WebView only gets an opaque token for each, plus the path to show, and
//! hands the token back to start a task. So the WebView cannot make the app read a
//! folder or write a file the user did not pick: a forged or stale token, or one issued
//! for another purpose (a pack source used as an extract destination), is refused.
//!
//! Tokens are 128 random bits (std's per-process random SipHash keys; no extra
//! dependency) and are kept for the last [`KEEP`] picks only.

use crate::error::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const KEEP: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A folder to pack.
    PackSource,
    /// The archive file to create.
    PackDest,
    /// The folder an extract writes into (a new subfolder of it, by default).
    ExtractParent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Picked {
    pub token: String,
    /// For display only.
    pub path: String,
    /// The last component (a default name for what is created from it).
    pub name: String,
}

struct Entry {
    token: String,
    role: Role,
    path: PathBuf,
}

#[derive(Default)]
struct State {
    keys: Option<(RandomState, RandomState)>,
    counter: u64,
    picks: VecDeque<Entry>,
    /// Paths of the last drop onto the window (by the window event, not the WebView).
    dropped: Vec<PathBuf>,
}

#[derive(Default)]
pub struct Picks {
    state: Mutex<State>,
}

impl Picks {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn issue(&self, role: Role, path: PathBuf) -> Picked {
        let mut s = self.state();
        s.counter += 1;
        let n = s.counter;
        let (a, b) = s
            .keys
            .get_or_insert_with(|| (RandomState::new(), RandomState::new()));
        let word = |k: &RandomState| {
            let mut h = k.build_hasher();
            h.write_u64(n);
            h.finish()
        };
        let token = format!("{:016x}{:016x}", word(a), word(b));
        let picked = Picked {
            token: token.clone(),
            path: path.display().to_string(),
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        if s.picks.len() == KEEP {
            s.picks.pop_front();
        }
        s.picks.push_back(Entry { token, role, path });
        picked
    }

    /// The path behind `token`, if it was issued for `role`.
    pub fn get(&self, token: &str, role: Role) -> AppResult<PathBuf> {
        self.state()
            .picks
            .iter()
            .find(|e| e.token == token && e.role == role)
            .map(|e| e.path.clone())
            .ok_or_else(|| {
                AppError::new(
                    ErrorKind::InvalidPath,
                    "unknown or expired choice; choose the location again",
                )
            })
    }

    /// Records what the window received in a drop (called from the window event).
    pub fn note_dropped(&self, paths: Vec<PathBuf>) {
        self.state().dropped = paths;
    }

    /// A pack-source token for `path`, only if it was part of the last drop and is a
    /// folder (not a link to one).
    pub fn claim_dropped_folder(&self, path: &str) -> Option<Picked> {
        let p = Path::new(path);
        let dropped = self.state().dropped.iter().any(|d| d == p);
        let is_dir = std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        (dropped && is_dir).then(|| self.issue(Role::PackSource, p.to_path_buf()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_bound_to_path_and_role() {
        let p = Picks::default();
        let a = p.issue(Role::PackSource, PathBuf::from("/data/src"));
        let b = p.issue(Role::PackDest, PathBuf::from("/data/out.corfs"));
        assert_ne!(a.token, b.token);
        assert_eq!(a.token.len(), 32);
        assert_eq!(a.name, "src");
        assert_eq!(
            p.get(&a.token, Role::PackSource).unwrap(),
            Path::new("/data/src")
        );
        assert_eq!(
            p.get(&b.token, Role::PackDest).unwrap(),
            Path::new("/data/out.corfs")
        );
        // The wrong purpose, a forged token, a path given as a token.
        assert_eq!(
            p.get(&a.token, Role::ExtractParent).unwrap_err().kind,
            ErrorKind::InvalidPath
        );
        for forged in [
            "",
            "0",
            "00000000000000000000000000000001",
            "/data/src",
            &b.token[1..],
        ] {
            assert!(p.get(forged, Role::PackSource).is_err(), "{forged:?}");
        }
        // Only the last KEEP picks are remembered.
        for i in 0..KEEP {
            p.issue(Role::PackSource, PathBuf::from(format!("/x{i}")));
        }
        assert!(p.get(&a.token, Role::PackSource).is_err());
    }

    #[test]
    fn only_dropped_folders_can_be_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("tree");
        std::fs::create_dir(&folder).unwrap();
        let file = dir.path().join("a.corfs");
        std::fs::write(&file, b"x").unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let p = Picks::default();
        let s = |p: &Path| p.display().to_string();
        assert!(
            p.claim_dropped_folder(&s(&folder)).is_none(),
            "nothing dropped yet"
        );
        p.note_dropped(vec![folder.clone(), file.clone()]);
        let got = p.claim_dropped_folder(&s(&folder)).unwrap();
        assert_eq!(p.get(&got.token, Role::PackSource).unwrap(), folder);
        assert!(p.claim_dropped_folder(&s(&file)).is_none(), "a file");
        assert!(p.claim_dropped_folder(&s(&other)).is_none(), "not dropped");
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            p.note_dropped(vec![link.clone()]);
            assert!(p.claim_dropped_folder(&s(&link)).is_none(), "a symlink");
        }
    }
}
