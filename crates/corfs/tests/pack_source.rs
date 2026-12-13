//! `pack_source` over a tree that is not the file system: the walk, not the source,
//! checks names and collisions.

use corfs::{PackEntry, PackSource, Result, WriteOptions, pack_source};
use std::io::Read;
use std::ops::ControlFlow;

fn none(_: &corfs::Progress<'_>) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

/// A source with the names it is given, for what the file system cannot list.
struct Names(Vec<&'static str>);

impl PackSource for Names {
    type Node = ();
    fn root(&self) {}
    fn list(&mut self, _: &(), out: &mut Vec<PackEntry<()>>) -> Result<()> {
        out.extend(self.0.iter().map(|n| PackEntry {
            name: n.to_string(),
            is_dir: false,
            node: (),
        }));
        Ok(())
    }
    fn read(&mut self, _: &(), f: &mut dyn FnMut(&mut dyn Read) -> Result<()>) -> Result<()> {
        f(&mut &b"x"[..])
    }
    fn origin(&self, _: &()) -> Option<String> {
        Some("from the test".into())
    }
}

#[test]
fn pack_source_checks_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    for (names, needle) in [
        (
            vec!["a/b"],
            "a/b (from the test): invalid path: contains '/'",
        ),
        (vec![".."], "'.' or '..'"),
        (vec![""], "invalid path: empty"),
        (
            vec!["a", "b", "a"],
            "a (from the test) and a (from the test): the same path",
        ),
    ] {
        let err = pack_source(&mut Names(names), &dst, WriteOptions::default(), none)
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "{needle:?} not in: {err}");
        assert!(!dst.exists());
    }
    pack_source(
        &mut Names(vec!["b", "a"]),
        &dst,
        WriteOptions::default(),
        none,
    )
    .unwrap();
    let ar = corfs::Archive::open_mapped(&dst).unwrap();
    ar.verify().unwrap();
    assert_eq!(ar.file_count().unwrap(), 2);
}
