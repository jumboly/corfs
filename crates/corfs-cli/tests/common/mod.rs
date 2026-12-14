//! What the `--expand` tests share: a scratch directory that is also the CLI's
//! temporary directory, so that leftovers can be looked for.
// Each test file compiles this module on its own and uses only part of it.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A test case's scratch space: the temporary directory the CLI is given (`TMPDIR`,
/// `TMP`, `TEMP`), so that leftovers of nested containers can be looked for, and a
/// directory for outputs.
pub struct Scratch {
    tmp: tempfile::TempDir,
}

impl Scratch {
    pub fn new() -> Scratch {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("temp")).unwrap();
        fs::create_dir(tmp.path().join("out")).unwrap();
        Scratch { tmp }
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.tmp.path().join(p)
    }

    pub fn corfs(&self, args: &[&dyn AsRef<std::ffi::OsStr>]) -> Output {
        let temp = self.path("temp");
        Command::new(env!("CARGO_BIN_EXE_corfs"))
            .args(args.iter().map(|a| a.as_ref()))
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .output()
            .unwrap()
    }

    /// No temporary copy of a nested container is left.
    pub fn assert_no_temp_left(&self) {
        let left: Vec<_> = fs::read_dir(self.path("temp")).unwrap().collect();
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    /// `pack` with `args` fails, saying each of `needles`, and leaves nothing.
    pub fn pack_fails(&self, src: &Path, args: &[&str], needles: &[&str]) -> String {
        let out = self.path("out/x.corfs");
        let mut a: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"pack", &src, &out];
        a.extend(args.iter().map(|s| s as &dyn AsRef<std::ffi::OsStr>));
        let o = self.corfs(&a);
        let err = String::from_utf8(o.stderr).unwrap();
        assert!(!o.status.success(), "unexpected success");
        for n in needles {
            assert!(err.contains(n), "{n:?} not in: {err}");
        }
        assert!(
            fs::read_dir(self.path("out")).unwrap().next().is_none(),
            "output or its temporary files left"
        );
        self.assert_no_temp_left();
        err
    }

    pub fn pack_ok(&self, src: &Path, dst: &Path, args: &[&str]) -> String {
        let mut a: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"pack", &src, &dst];
        a.extend(args.iter().map(|s| s as &dyn AsRef<std::ffi::OsStr>));
        let o = self.corfs(&a);
        assert!(
            o.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        self.assert_no_temp_left();
        String::from_utf8(o.stdout).unwrap()
    }
}

/// Writes `data` at `path`, making its parent directories.
pub fn write(path: &Path, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}
