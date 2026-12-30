//! The test volumes (see `data/README.md`), running the tool on them, and changing them.

// Each test file uses its part of this.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

pub fn run(args: &[&dyn AsRef<OsStr>]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_corfs-pack-ntfs"))
        .args(args.iter().map(|a| a.as_ref()))
        .output()
        .unwrap()
}

pub fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

pub fn fail(out: Output) -> String {
    // 1, not the code of a crash.
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{err}");
    err
}

fn get(b: &[u8], at: usize, n: usize) -> usize {
    let mut v = [0; 8];
    v[..n].copy_from_slice(&b[at..at + n]);
    u64::from_le_bytes(v) as usize
}

/// A volume in memory, to be changed as a damaged one would be.
#[derive(Clone)]
pub struct Volume(pub Vec<u8>);

impl Volume {
    pub fn open(name: &str) -> Volume {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let gz = std::fs::read(data.join(name)).unwrap();
        let mut v = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut v)
            .unwrap();
        Volume(v)
    }

    /// Where file record `n` is. The volumes are small and fresh: `$MFT` is contiguous as
    /// far as it is changed here.
    fn at(&self, n: usize) -> usize {
        let cluster = get(&self.0, 11, 2) * get(&self.0, 13, 1);
        get(&self.0, 0x30, 8) * cluster + n * 1024
    }

    /// Changes file record `n`, given without its update sequence applied.
    pub fn edit(&mut self, n: usize, f: impl FnOnce(&mut Vec<u8>)) {
        let at = self.at(n);
        let mut rec = self.record(n).unwrap();
        f(&mut rec);
        assert_eq!(rec.len(), 1024);
        let usa = get(&rec, 4, 2);
        for i in 1..=2 {
            rec.copy_within(i * 512 - 2..i * 512, usa + 2 * i);
            rec.copy_within(usa..usa + 2, i * 512 - 2);
        }
        self.0[at..at + 1024].copy_from_slice(&rec);
    }

    fn record(&self, n: usize) -> Option<Vec<u8>> {
        let at = self.at(n);
        let mut rec = self.0.get(at..at + 1024)?.to_vec();
        if &rec[..4] != b"FILE" || get(&rec, 0x2C, 4) != n {
            return None;
        }
        let usa = get(&rec, 4, 2);
        for i in 1..=2 {
            rec.copy_within(usa + 2 * i..usa + 2 * i + 2, i * 512 - 2);
        }
        Some(rec)
    }

    /// The record of the file or directory at `path`.
    pub fn find(&self, path: &str) -> usize {
        path.split('/').fold(5, |dir, name| {
            let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            (16..2000)
                .filter_map(|n| self.record(n).map(|r| (n, r)))
                .find(|(_, r)| {
                    attributes(r).any(|(ty, a)| {
                        let v = a + get(r, a + 0x14, 2);
                        ty == 0x30
                            && get(r, v, 6) == dir
                            && r[v + 0x42..].starts_with(&name)
                            && get(r, v + 0x40, 1) * 2 == name.len()
                    })
                })
                .unwrap_or_else(|| panic!("{path}: no such file"))
                .0
        })
    }

    /// The reference to record `n`: its number and its sequence number.
    pub fn reference(&self, n: usize) -> u64 {
        n as u64 | (get(&self.record(n).unwrap(), 0x10, 2) as u64) << 48
    }

    /// Changes the name of `from` in directory `dir` to one as long, wherever the volume
    /// has it (the index of `dir`, the file's own record).
    pub fn rename(&mut self, dir: &str, from: &str, to: &str) {
        let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        let (from, to) = (utf16(from), utf16(to));
        assert_eq!(from.len(), to.len());
        let parent = self.reference(self.find(dir)).to_le_bytes();
        let mut renamed = 0;
        for key in (0..self.0.len() - 0x250).step_by(8) {
            let name = key + 0x42..key + 0x42 + from.len();
            if self.0[key..key + 8] == parent
                && usize::from(self.0[key + 0x40]) * 2 == from.len()
                && self.0[name.clone()] == from
            {
                // Not where the update sequence keeps its check value.
                assert!(name.clone().all(|at| at % 512 < 510));
                self.0[name].copy_from_slice(&to);
                renamed += 1;
            }
        }
        assert!(renamed > 0);
    }

    /// The volume as an image file in `dir`.
    pub fn write(&self, dir: &Path) -> std::path::PathBuf {
        let path = dir.join("volume.img");
        std::fs::write(&path, &self.0).unwrap();
        path
    }
}

/// The attributes of a record: type and offset.
fn attributes(rec: &[u8]) -> impl Iterator<Item = (usize, usize)> {
    let mut at = get(rec, 0x14, 2);
    std::iter::from_fn(move || {
        let ty = get(rec, at, 4);
        let here = at;
        at += get(rec, at + 4, 4);
        (ty != 0xFFFF_FFFF).then_some((ty, here))
    })
}

/// The offset of the attribute of type `ty`.
pub fn attribute(rec: &[u8], ty: usize) -> usize {
    attributes(rec).find(|a| a.0 == ty).unwrap().1
}

/// The offset of the value of the resident attribute of type `ty`.
pub fn value(rec: &[u8], ty: usize) -> usize {
    let a = attribute(rec, ty);
    assert_eq!(rec[a + 8], 0, "resident");
    a + get(rec, a + 0x14, 2)
}

/// The offset of the entry for `name` in a directory's index root, or of its last entry
/// (which has no name) for `None`. An entry's key, a `$FILE_NAME`, is 16 bytes into it.
pub fn index_entry(rec: &[u8], name: Option<&str>) -> usize {
    let node = value(rec, 0x90) + 0x10;
    let mut at = node + get(rec, node, 4);
    loop {
        if rec[at + 12] & 2 != 0 {
            assert_eq!(name, None, "not in the index root");
            return at;
        }
        let key = at + 16;
        let units: Vec<u16> = (0..get(rec, key + 0x40, 1))
            .map(|i| get(rec, key + 0x42 + 2 * i, 2) as u16)
            .collect();
        if name.is_some_and(|n| n == String::from_utf16(&units).unwrap()) {
            return at;
        }
        at += get(rec, at + 8, 2);
    }
}
