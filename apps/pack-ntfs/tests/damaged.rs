//! Volumes that do not read as the file system would show them must be refused: each test
//! changes a good one (packed first, to know that the change is what is refused).

mod common;

use common::{Volume, attribute, fail, index_entry, ok, run, value};

/// Packs `dir` of the volume before and after `change`, and returns the error of the latter.
fn refused(dir: &str, change: impl FnOnce(&mut Volume)) -> String {
    let t = tempfile::tempdir().unwrap();
    let mut v = Volume::open("testvol.gz");
    ok(run(&[
        &v.write(t.path()),
        &dir,
        &t.path().join("good.corfs"),
    ]));
    change(&mut v);
    let out = t.path().join("bad.corfs");
    let e = fail(run(&[&v.write(t.path()), &dir, &out]));
    assert!(!out.exists());
    e
}

const REPARSE_FLAG: usize = 0x400;

fn put(rec: &mut [u8], at: usize, v: &[u8]) {
    rec[at..at + v.len()].copy_from_slice(v);
}

#[test]
fn a_volume_marked_dirty() {
    let e = refused("plain", |v| {
        v.edit(3, |r| {
            let flags = value(r, 0x70) + 10;
            r[flags] |= 1;
        })
    });
    assert!(e.contains("not detached cleanly"), "{e}");
    assert!(e.contains("Mount a copy of the image in Windows"), "{e}");
}

/// A restart page of `$LogFile` with one client, which has the log open.
fn restart_page(lsn: u64, clean: bool) -> Vec<u8> {
    let mut p = vec![0u8; 4096];
    put(&mut p, 0x00, b"RSTR\x1E\x00\x09\x00"); // update sequence: at 0x1E, 9 entries
    put(&mut p, 0x10, &4096u32.to_le_bytes());
    put(&mut p, 0x14, &4096u32.to_le_bytes());
    put(&mut p, 0x18, &[0x30, 0, 1, 0, 1, 0]); // restart area at 0x30, version 1.1
    put(&mut p, 0x30, &lsn.to_le_bytes());
    put(&mut p, 0x38, &[1, 0, 0xFF, 0xFF, 0, 0]);
    p[0x3E] = if clean { 2 } else { 0 };
    p
}

#[test]
fn a_log_that_is_not_closed() {
    // mkntfs puts the log (2 MiB, all 0xFF) at 4 MiB of this volume.
    const LOG: usize = 4 << 20;
    let with_log = |v: &mut Volume, second_is_clean| {
        assert!(v.0[LOG..LOG + (2 << 20)].iter().all(|&b| b == 0xFF));
        put(&mut v.0, LOG, &restart_page(1, true));
        put(&mut v.0, LOG + 4096, &restart_page(2, second_is_clean));
    };
    let e = refused("plain", |v| with_log(v, false));
    assert!(e.contains("not detached cleanly"), "{e}");
    assert!(e.contains("$LogFile"), "{e}");

    let t = tempfile::tempdir().unwrap();
    let mut v = Volume::open("testvol.gz");
    with_log(&mut v, true);
    let out = t.path().join("a.corfs");
    ok(run(&[&v.write(t.path()), &"plain", &out]));
}

#[test]
fn an_index_entry_whose_child_block_is_missing() {
    let e = refused("plain/many", |v| {
        v.edit(v.find("plain/many"), |r| {
            // The last entry of the root points to a block. Cut down to its header, it
            // still says so, but not to which.
            let last = index_entry(r, None);
            assert_eq!((r[last + 8], r[last + 12]), (24, 3));
            r[last + 8] = 16;
        })
    });
    assert!(e.contains("child block but no VCN"), "{e}");
}

#[test]
fn an_entry_that_belongs_to_another_directory() {
    // The record number of the parent, then its sequence number.
    for at in [0, 6] {
        let e = refused("vdl", |v| {
            v.edit(v.find("vdl"), |r| {
                let key = index_entry(r, Some("file")) + 16;
                r[key + at] ^= 1;
            })
        });
        assert!(e.contains("another directory as its parent"), "{e}");
    }
}

#[test]
fn a_reparse_point_without_its_flag() {
    let t = tempfile::tempdir().unwrap();
    let mut v = Volume::open("testvol.gz");
    let clear = |r: &mut Vec<u8>, at: usize| {
        assert_eq!(usize::from(r[at + 1]) << 8 & REPARSE_FLAG, REPARSE_FLAG);
        r[at + 1] &= !(REPARSE_FLAG >> 8) as u8;
    };
    v.edit(v.find("reparse"), |r| {
        let at = index_entry(r, Some("file")) + 16 + 0x38;
        clear(r, at);
    });
    v.edit(v.find("reparse/file"), |r| {
        let at = value(r, 0x10) + 0x20;
        clear(r, at);
    });
    let out = t.path().join("a.corfs");
    let e = fail(run(&[&v.write(t.path()), &"reparse", &out]));
    assert!(e.contains("file: a reparse point"), "{e}");
}

/// Gives the record an attribute list of these attribute types. The last is in extension
/// record 9999, the others in the record itself.
fn add_attribute_list(v: &mut Volume, n: usize, types: &[u32]) {
    let own = v.reference(n);
    v.edit(n, |r| {
        let mut list = vec![0u8; 24];
        for (i, ty) in types.iter().enumerate() {
            let mut e = [0u8; 32];
            put(&mut e, 0, &ty.to_le_bytes());
            put(&mut e, 4, &[32, 0, 0, 0x1A]);
            let extension = i + 1 == types.len();
            let segment = if extension { 9999 | 1 << 48 } else { own };
            put(&mut e, 0x10, &segment.to_le_bytes());
            list.extend(e);
        }
        let len = list.len() as u32;
        put(&mut list, 0, &0x20u32.to_le_bytes());
        put(&mut list, 4, &len.to_le_bytes());
        put(&mut list, 0x10, &(len - 24).to_le_bytes());
        put(&mut list, 0x14, &24u16.to_le_bytes());
        let at = attribute(r, 0x30);
        let used = u32::from_le_bytes(r[0x18..0x1C].try_into().unwrap());
        assert!(used + len <= 1016);
        r.splice(at..at, list);
        r.truncate(1024);
        put(r, 0x18, &(used + len).to_le_bytes());
    });
}

#[test]
fn a_reparse_point_in_an_extension_record() {
    let e = refused("plain", |v| {
        // An alternate stream there is nothing to refuse.
        let mut good = v.clone();
        let n = v.find("plain/resident");
        add_attribute_list(&mut good, n, &[0x10, 0x30, 0x80, 0x100]);
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("a.corfs");
        ok(run(&[&good.write(t.path()), &"plain", &out]));

        add_attribute_list(v, n, &[0x10, 0x30, 0x80, 0xC0]);
    });
    assert!(e.contains("resident: a reparse point"), "{e}");
}

#[test]
fn a_hole_in_a_stream_that_is_not_sparse() {
    let e = refused("plain", |v| {
        v.edit(v.find("plain/sparse"), |r| {
            let flags = attribute(r, 0x80) + 12;
            assert_eq!(r[flags + 1], 0x80);
            r[flags + 1] = 0;
        })
    });
    assert!(e.contains("sparse: part of the stream"), "{e}");
}

#[test]
fn a_directory_inside_itself() {
    let e = refused("compressed", |v| {
        let top = v.reference(v.find("compressed"));
        v.edit(v.find("compressed/dir"), |r| {
            let entry = index_entry(r, Some("file"));
            put(r, entry, &top.to_le_bytes());
            r[entry + 16 + 0x38 + 3] |= 0x10; // a directory
        })
    });
    assert!(e.contains("twice"), "{e}");
}
