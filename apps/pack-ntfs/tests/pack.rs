//! Packs small real NTFS volumes (see `data/README.md`), as raw images and wrapped in a
//! fixed VHD, and checks what the archives hold.

mod common;

use common::{Volume, fail, ok, run};
use corfs::{Archive, Stat};
use std::path::Path;

/// A fixed VHD footer for a disk of `size` bytes.
fn vhd_footer(size: u64) -> Vec<u8> {
    let mut f = vec![0u8; 512];
    f[..8].copy_from_slice(b"conectix");
    f[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
    f[40..48].copy_from_slice(&size.to_be_bytes());
    f[48..56].copy_from_slice(&size.to_be_bytes());
    f[60..64].copy_from_slice(&2u32.to_be_bytes());
    let sum = f.iter().fold(0u32, |s, &x| s.wrapping_add(u32::from(x)));
    f[64..68].copy_from_slice(&(!sum).to_be_bytes());
    f
}

fn pack(image: &Path, dir: &str, out: &Path) -> Archive {
    ok(run(&[&image, &dir, &out]));
    Archive::open_mapped(out).unwrap()
}

fn check(a: &Archive) {
    let get = |p: &str| a.get(p).unwrap().unwrap().into_owned();
    assert_eq!(get("empty-file"), b"");
    assert_eq!(get("resident"), b"12345");
    assert_eq!(get("nonresident"), "12345".repeat(600).as_bytes());
    let sparse = get("sparse");
    assert_eq!(sparse.len(), 500_005);
    assert_eq!(&sparse[..5], b"12345");
    assert!(sparse[5..500_000].iter().all(|&b| b == 0));
    assert_eq!(&sparse[500_000..], b"11111");
    let big: String = (0..20000).map(|i| format!("line {i}\n")).collect();
    assert_eq!(get("big"), big.as_bytes());
    // Each name of a hard-linked file is a path of its own.
    assert_eq!(get("hardlink-a"), b"linked");
    assert_eq!(get("hardlink-b"), b"linked");
    // The main stream only.
    assert_eq!(get("with-stream"), b"main");
    assert_eq!(get("caf\u{e9}"), b"caf");
    assert_eq!(a.read_dir("many").unwrap().len(), 300);
    assert_eq!(get("many/f299"), b"299");
    assert_eq!(a.stat("empty-dir").unwrap(), Some(Stat::Dir));
    assert_eq!(a.file_count(), 9 + 300);
    a.verify().unwrap();
}

#[test]
fn packs_a_raw_image_and_a_fixed_vhd_to_the_same_bytes() {
    let t = tempfile::tempdir().unwrap();
    let mut vol = Volume::open("testvol.gz");
    let (a, b) = (t.path().join("a.corfs"), t.path().join("b.corfs"));
    check(&pack(&vol.write(t.path()), "plain", &a));
    vol.0.extend(vhd_footer(vol.0.len() as u64));
    check(&pack(&vol.write(t.path()), "plain", &b));
    assert!(std::fs::read(a).unwrap() == std::fs::read(b).unwrap());
}

#[test]
fn finds_the_directory_ignoring_case() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let a = pack(&img, "PLAIN/Many", &t.path().join("a.corfs"));
    assert_eq!(a.file_count(), 300);
    assert_eq!(&*a.get("f7").unwrap().unwrap(), b"7");
    for missing in ["nope", "plain/resident"] {
        let e = fail(run(&[&img, &missing, &t.path().join("b.corfs")]));
        assert!(e.contains("no such directory"), "{e}");
    }
}

#[test]
fn counts_files_and_source_bytes() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol512.gz").write(t.path());
    // f holds the name of its directory, a number from 0 to 511. With duplicates stored
    // once or not, the source has as many bytes.
    let bytes = 10 + 90 * 2 + 412 * 3;
    for dedup in ["none", "archive"] {
        let out = t.path().join(dedup);
        let s = ok(run(&[&img, &"many", &out, &"--dedup", &dedup]));
        assert!(s.contains("files:         512\n"), "{s}");
        assert!(s.contains(&format!("source bytes:  {bytes}\n")), "{s}");
    }
}

#[test]
fn reads_what_the_os_reads_differently_from_the_disk() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    // LZNT1-compressed: decompressed.
    let a = pack(&img, "compressed", &t.path().join("c.corfs"));
    let text: String = (0..4000).map(|i| format!("compress me {i}\n")).collect();
    assert_eq!(&*a.get("dir/file").unwrap().unwrap(), text.as_bytes());
    // Initialized up to 1000 bytes: zeros past them, whatever the clusters hold.
    let a = pack(&img, "vdl", &t.path().join("v.corfs"));
    let got = a.get("file").unwrap().unwrap();
    assert_eq!(got.len(), 6000);
    assert_eq!(&got[..1000], "vdl.".repeat(250).as_bytes());
    assert!(got[1000..].iter().all(|&b| b == 0));
}

#[test]
fn refuses_what_it_cannot_read_as_the_os_would() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    for (dir, why) in [("reparse", "reparse point"), ("encrypted", "encrypted")] {
        let e = fail(run(&[&img, &dir, &t.path().join("a.corfs")]));
        assert!(e.contains(why), "{dir}: {e}");
    }
}

#[test]
fn reads_records_that_span_two_fragments_of_the_mft() {
    // 512-byte clusters and 1 KiB records: $MFT's runs have odd lengths, so some records
    // are split between two runs.
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol512.gz").write(t.path());
    let a = pack(&img, "many", &t.path().join("a.corfs"));
    assert_eq!(a.file_count(), 512);
    for i in 0..512 {
        assert_eq!(
            &*a.get(&format!("{i}/f")).unwrap().unwrap(),
            i.to_string().as_bytes()
        );
    }
    a.verify().unwrap();
}

#[test]
fn refuses_a_truncated_volume() {
    let t = tempfile::tempdir().unwrap();
    let mut vol = Volume::open("testvol.gz");
    vol.0.truncate(300_000);
    let out = t.path().join("a.corfs");
    fail(run(&[&vol.write(t.path()), &"", &out]));
    assert!(!out.exists());
}

/// While the image is attached, the system holds it open for writing.
#[cfg(windows)]
#[test]
fn refuses_an_image_open_for_writing() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let out = t.path().join("a.corfs");
    let writer = std::fs::OpenOptions::new().write(true).open(&img).unwrap();
    let e = fail(run(&[&img, &"plain", &out]));
    assert!(e.contains("detach it first"), "{e}");
    drop(writer);
    ok(run(&[&img, &"plain", &out]));
}
