//! Case-insensitive archives (spec §6.4): looked up in any ASCII case, names kept as
//! spelled; everything else (non-ASCII letters, unflagged archives) case-sensitive.

use corfs::remote::{RangeSource, RemoteOptions};
use corfs::{
    Archive, ArchiveWriter, Dedup, Entry, Error, FormatError, Stat, WriteOptions, extract, pack_dir,
};
use corfs_core::{Extent, Header, Kind, Table, TableBuilder, crc32c, decode_key, entry_key};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn ci(block_size: usize) -> WriteOptions {
    WriteOptions {
        dedup: Dedup::None,
        block_size,
        case_insensitive: true,
        root_reserve: 0,
    }
}

/// The archive bytes and the log of requested `(offset, len)` ranges.
type Shared = (Vec<u8>, Mutex<Vec<(u64, u64)>>);

/// In-memory range source that logs requests.
#[derive(Clone)]
struct Mem(Arc<Shared>);

impl Mem {
    fn new(b: Vec<u8>) -> Mem {
        Mem(Arc::new((b, Mutex::new(Vec::new()))))
    }

    fn take(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut *self.0.1.lock().unwrap())
    }
}

impl RangeSource for Mem {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        self.0.1.lock().unwrap().push((offset, len));
        Ok(self.0.0[offset as usize..(offset + len) as usize].to_vec())
    }

    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        let n = (max_len as usize).min(self.0.0.len());
        self.0.1.lock().unwrap().push((0, n as u64));
        Ok(self.0.0[..n].to_vec())
    }
}

/// One call to the writer: a file with data, or a directory.
type Item = (String, Option<Vec<u8>>);

/// Writes `items` in the writer's order: by real key for files, `fold(path) + "/"`
/// for directories (spec §6.4).
fn write(dst: &Path, opts: WriteOptions, items: &[Item]) {
    let mut sorted: Vec<(Vec<u8>, &Item)> = items
        .iter()
        .map(|it| {
            let k = match &it.1 {
                Some(_) => entry_key(Kind::File, it.0.as_bytes(), opts.case_insensitive),
                None => format!("{}/", it.0.to_ascii_lowercase()).into_bytes(),
            };
            (k, it)
        })
        .collect();
    sorted.sort();
    let mut w = ArchiveWriter::create(dst, opts).unwrap();
    for (_, (p, d)) in sorted {
        match d {
            Some(d) => w.add(p, &mut d.as_slice()).unwrap(),
            None => w.add_dir(p).unwrap(),
        }
    }
    w.finish().unwrap();
}

fn file(p: &str, d: &str) -> Item {
    (p.to_owned(), Some(d.as_bytes().to_vec()))
}

fn dir(p: &str) -> Item {
    (p.to_owned(), None)
}

fn sample() -> Vec<Item> {
    vec![
        file("README.md", "readme"),
        file("Map/Osaka/ROADS.SHP", "shp"),
        file("Map/Osaka/Roads.DBF", "dbf"),
        file("Map/osaka/../x", "never"), // filtered below: invalid
        file("map.txt", "lower"),
        file("É/x", "e-acute upper"),
        file("é/x", "e-acute lower"),
        file("日本/Ａ.txt", "full-width upper"),
        file("日本/ａ.txt", "full-width lower"),
        dir("Map/EMPTY"),
    ]
    .into_iter()
    .filter(|(p, _)| !p.contains(".."))
    .collect()
}

/// Every key of an archive file, in order.
fn all_keys(bytes: &[u8]) -> Vec<Vec<u8>> {
    let h = Header::parse(bytes).unwrap();
    let slice = |e: Extent| &bytes[e.offset as usize..(e.offset + e.length) as usize];
    let root = Table::parse(slice(h.root)).unwrap();
    let mut keys = Vec::new();
    for b in 0..root.len() {
        let t = Table::parse(slice(root.extent(b).unwrap())).unwrap();
        let mut c = t.cursor(0).unwrap();
        while let Some((k, _)) = c.next().unwrap() {
            keys.push(k.to_vec());
        }
    }
    keys
}

/// Upper, lower and alternating-case variants of a path.
fn variants(p: &str) -> Vec<String> {
    let alt: String = p
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    vec![
        p.to_owned(),
        p.to_ascii_lowercase(),
        p.to_ascii_uppercase(),
        alt,
    ]
}

fn names(list: Vec<corfs::DirEntry>) -> Vec<String> {
    list.into_iter().map(|e| e.name).collect()
}

#[test]
fn any_case_finds_the_entry_and_listings_keep_spellings() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("ci.corfs");
    write(&dst, ci(64), &sample());
    let local = Archive::open_mapped(&dst).unwrap();
    local.verify().unwrap();
    assert!(local.header().unwrap().case_insensitive);
    let bytes = fs::read(&dst).unwrap();
    let remote = Archive::open_remote(Mem::new(bytes.clone()), RemoteOptions::default()).unwrap();

    for (p, d) in sample().iter().filter_map(|(p, d)| Some((p, d.as_ref()?))) {
        // ASCII variants only: `É` and `é` are different names.
        for q in variants(p) {
            assert_eq!(local.get(&q).unwrap().as_deref(), Some(d.as_slice()), "{q}");
            assert_eq!(remote.get(&q).unwrap().as_deref(), Some(&d[..]), "{q}");
            assert!(local.open_file(&q).unwrap().is_some(), "{q}");
            assert!(remote.open_file(&q).unwrap().is_some(), "{q}");
            let m = Some((Kind::File, d.len() as u64));
            assert_eq!(local.stat(&q).unwrap().map(kl), m, "{q}");
            assert_eq!(remote.stat(&q).unwrap().map(kl), m, "{q}");
        }
    }
    for d in ["map", "MAP", "Map/OSAKA", "mAp/empty"] {
        assert_eq!(local.stat(d).unwrap(), Some(Stat::Dir), "{d}");
        assert_eq!(remote.stat(d).unwrap(), Some(Stat::Dir), "{d}");
        assert_eq!(
            local.read_dir(d).unwrap(),
            remote.read_dir(d).unwrap(),
            "{d}"
        );
    }
    // Listings show the stored spellings, in key order.
    assert_eq!(names(local.read_dir("MAP").unwrap()), ["EMPTY", "Osaka"]);
    assert_eq!(
        names(local.read_dir("map/osaka").unwrap()),
        ["Roads.DBF", "ROADS.SHP"]
    );
    assert_eq!(
        names(local.read_dir("").unwrap()),
        ["map.txt", "README.md", "Map", "É", "é", "日本"]
    );
    assert_eq!(names(local.read_dir("日本").unwrap()), ["Ａ.txt", "ａ.txt"]);
    // Non-ASCII stays case-sensitive.
    assert_eq!(
        local.get("é/x").unwrap().as_deref(),
        Some(&b"e-acute lower"[..])
    );
    assert_eq!(
        local.get("É/X").unwrap().as_deref(),
        Some(&b"e-acute upper"[..])
    );
    assert_eq!(
        local.get("日本/ａ.TXT").unwrap().as_deref(),
        Some(&b"full-width lower"[..])
    );
    // Misses in both readers.
    for miss in [
        "",
        "map/osaka/roads",
        "Map/Osaka/ROADS.SH",
        "map.tx",
        "zzz",
        "\u{FFFF}",
    ] {
        assert_eq!(local.get(miss).unwrap(), None, "{miss}");
        assert_eq!(remote.get(miss).unwrap(), None, "{miss}");
    }

    // Names already lower-case carry no spelling: their key ends at 0xFE.
    for k in all_keys(&bytes) {
        let d = decode_key(&k, true, b"").unwrap();
        let lower = d.spelling == d.name;
        assert_eq!(
            k.last() == Some(&0xFE),
            lower,
            "{:?}",
            k.escape_ascii().to_string()
        );
    }

    // Full paths from `entries` are spelled as written, ancestors included.
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    let mut e = local.entries().unwrap();
    while let Some(entry) = e.next().unwrap() {
        match entry {
            Entry::File { path, data, .. } => {
                files.insert(path.to_owned(), data.to_vec());
            }
            Entry::Dir { path } => {
                dirs.insert(path.to_owned());
            }
        }
    }
    let want: BTreeMap<String, Vec<u8>> = sample()
        .into_iter()
        .filter_map(|(p, d)| Some((p, d?)))
        .collect();
    assert_eq!(files, want);
    let want_dirs: BTreeSet<String> = ["Map", "Map/EMPTY", "Map/Osaka", "É", "é", "日本"]
        .map(String::from)
        .into();
    assert_eq!(dirs, want_dirs);

    // Paging with a name in another spelling resumes at the same place.
    let mut after = Vec::new();
    let _ = local.list(
        "MAP/OSAKA",
        None,
        Some(("ROADS.dbf", Kind::File)),
        |n, _| {
            after.push(n.to_owned());
            ControlFlow::<()>::Continue(())
        },
    );
    assert_eq!(after, ["ROADS.SHP"]);
    // An empty name: an error, not "nothing after it" (`fold(c) FE > FE` never holds).
    let r = local.list("MAP/OSAKA", None, Some(("", Kind::File)), |_, _| {
        ControlFlow::<()>::Continue(())
    });
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn extract_restores_spellings() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    for (p, d) in [
        ("Docs/Guide.TXT", "guide"),
        ("Docs/sub/README", "readme"),
        ("Docs/sub/a", "a"),
        ("MiXeD/CaSe/File.Bin", "bin"),
        ("lower/x", "x"),
        ("Top.md", "top"),
    ] {
        let path = src.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, d).unwrap();
    }
    fs::create_dir_all(src.join("Empty/NESTED")).unwrap();
    let dst = tmp.path().join("x.corfs");
    pack_dir(&src, &dst, ci(64)).unwrap();
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    let out = tmp.path().join("out");
    extract(&a, &out).unwrap();
    // Compare the names as stored on disk (this volume may ignore case, so `exists`
    // would not tell), and the bytes.
    fn tree(dir: &Path, prefix: &str, out: &mut Vec<(String, Option<Vec<u8>>)>) {
        let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        v.sort_by_key(|e| e.file_name());
        for e in v {
            let p = format!("{prefix}{}", e.file_name().into_string().unwrap());
            if e.file_type().unwrap().is_dir() {
                out.push((p.clone(), None));
                tree(&e.path(), &format!("{p}/"), out);
            } else {
                out.push((p, Some(fs::read(e.path()).unwrap())));
            }
        }
    }
    let (mut want, mut got) = (Vec::new(), Vec::new());
    tree(&src, "", &mut want);
    tree(&out, "", &mut got);
    assert_eq!(got, want);
    assert!(got.iter().any(|(p, _)| p == "MiXeD/CaSe/File.Bin"));
}

/// With `block_size` 1 every key is the first of its block: the case the exact-match
/// procedure gets wrong (spec §5, §6.4). Every entry is looked up in several spellings,
/// locally and remotely, with one block fetch per cold lookup.
/// The first request of an open asks for the header only: these archives are smaller
/// than the default prefix and would arrive whole, leaving no block to fetch.
fn header_only() -> RemoteOptions {
    RemoteOptions {
        open_prefix_bytes: 64,
        ..RemoteOptions::default()
    }
}

#[test]
fn block_first_keys_are_found_in_any_case() {
    let tmp = tempfile::tempdir().unwrap();
    let items: Vec<Item> = vec![
        file("a", "1"),
        file("aB", "2"),
        file("a.b", "3"),
        file("A-b", "4"),
        file("x/a", "5"),
        file("x/AB", "6"),
        file("x/a.B/c", "7"),
        dir("x/Ab-"),
        file("Z", "8"),
    ];
    for bs in [1, 40, 64, 100, 4096] {
        let dst = tmp.path().join(format!("{bs}.corfs"));
        write(&dst, ci(bs), &items);
        let local = Archive::open_mapped(&dst).unwrap();
        local.verify().unwrap();
        let src = Mem::new(fs::read(&dst).unwrap());
        let mut paths = Vec::new();
        let mut e = local.entries().unwrap();
        while let Some(entry) = e.next().unwrap() {
            paths.push(match entry {
                Entry::File { path, .. } => (path.to_owned(), true),
                Entry::Dir { path } => (path.to_owned(), false),
            });
        }
        assert_eq!(paths.len(), items.len() + 2, "{bs}: {paths:?}"); // + dirs x, x/a.B
        for (p, is_file) in &paths {
            for q in variants(p) {
                let fresh = Archive::open_remote(src.clone(), header_only()).unwrap();
                src.take();
                if *is_file {
                    assert!(local.get(&q).unwrap().is_some(), "{bs} {q}");
                    assert!(fresh.open_file(&q).unwrap().is_some(), "{bs} {q}");
                } else {
                    assert_eq!(local.stat(&q).unwrap(), Some(Stat::Dir), "{bs} {q}");
                    assert_eq!(fresh.stat(&q).unwrap(), Some(Stat::Dir), "{bs} {q}");
                }
                let fetched = src.take().len();
                if *is_file {
                    assert_eq!(fetched, 1, "{bs} {q}: one block per cold file lookup");
                } else {
                    // `stat` tries the file key first (index.rs), so a directory
                    // may touch a second block.
                    assert!((1..=2).contains(&fetched), "{bs} {q}: {fetched} blocks");
                }
            }
        }
        // Request counts as in a case-sensitive archive: open 2 (header, then the root
        // at the end), cold file 2, warm 1.
        for (p, _) in paths.iter().filter(|(_, f)| *f) {
            let fresh = Archive::open_remote(src.clone(), header_only()).unwrap();
            assert_eq!(src.take().len(), 2, "open");
            fresh.get(&p.to_ascii_uppercase()).unwrap().unwrap();
            assert_eq!(src.take().len(), 2, "{bs} cold get {p}");
            fresh.get(&p.to_ascii_lowercase()).unwrap().unwrap();
            assert_eq!(src.take().len(), 1, "{bs} warm get {p}");
        }
        // Below the first key, above the last, between keys: nothing.
        for miss in ["", "0", "a.", "aa", "zz", "x/a.b", "x/ab-/q", "\u{FFFF}"] {
            assert_eq!(local.get(miss).unwrap(), None, "{bs} {miss}");
        }
        // Listings in key order (a name sorts after longer names it begins).
        assert_eq!(
            names(local.read_dir("").unwrap()),
            ["A-b", "a.b", "aB", "a", "Z", "x"]
        );
        assert_eq!(
            names(local.read_dir("X").unwrap()),
            ["AB", "a", "a.B", "Ab-"]
        );
        let remote = Archive::open_remote(src.clone(), RemoteOptions::default()).unwrap();
        assert_eq!(local.read_dir("x").unwrap(), remote.read_dir("X").unwrap());
        assert_eq!(names(local.read_dir("x/A.b").unwrap()), ["c"]);
    }
}

#[test]
fn writer_order_and_pack_dir_agree() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let files = ["a", "aB", "a.b", "A-b", "b/c", "B.d/E"];
    for p in files {
        let path = src.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, p).unwrap();
    }
    let packed = tmp.path().join("p.corfs");
    pack_dir(&src, &packed, ci(64)).unwrap();
    // `pack_dir` reserves room for the root (data starts after it); match it by hand.
    let a = Archive::open_mapped(&packed).unwrap();
    assert_eq!(a.header().unwrap().root.offset, 64, "front root");
    let mut e = a.entries().unwrap();
    let mut data_start = u64::MAX;
    while let Some(entry) = e.next().unwrap() {
        if let Entry::File { extent, .. } = entry {
            data_start = data_start.min(extent.offset);
        }
    }
    let by_hand = tmp.path().join("h.corfs");
    let items: Vec<Item> = files.iter().map(|p| file(p, p)).collect();
    let opts = WriteOptions {
        root_reserve: data_start - 64,
        ..ci(64)
    };
    write(&by_hand, opts, &items);
    assert_eq!(fs::read(&packed).unwrap(), fs::read(&by_hand).unwrap());
    // Plain name order is not the key order: `a` before `aB` is rejected.
    let mut w = ArchiveWriter::create(&tmp.path().join("o.corfs"), ci(64)).unwrap();
    w.add("a", &mut &b""[..]).unwrap();
    let msg = w.add("aB", &mut &b""[..]).unwrap_err().to_string();
    assert!(msg.contains("out of order"), "{msg}");
}

#[test]
fn collisions_and_spelling_mismatches_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    // (calls, both names the message must contain); a trailing '/' means add_dir.
    let cases: &[(&[&str], &str, &str)] = &[
        (&["README.TXT", "Readme.txt"], "README.TXT", "Readme.txt"),
        (&["Readme.txt", "README.TXT"], "Readme.txt", "README.TXT"),
        (&["Map/", "map/"], "Map", "map"),
        (&["Map", "map/"], "Map", "map"),
        (&["Map", "map/x"], "Map", "map"),
        (&["d/Map", "d/MAP/x"], "d/Map", "d/MAP"),
        (&["Map/a.txt", "map/b.txt"], "Map", "map"),
        (&["Data/", "data/x"], "Data", "data"),
        (&["Data/", "DATA/"], "Data", "DATA"),
    ];
    for (i, (calls, a, b)) in cases.iter().enumerate() {
        let mut w = ArchiveWriter::create(&tmp.path().join(format!("{i}.corfs")), ci(64)).unwrap();
        let add = |w: &mut ArchiveWriter, p: &str| match p.strip_suffix('/') {
            Some(d) => w.add_dir(d),
            None => w.add(p, &mut &b"x"[..]),
        };
        let mut result = Ok(());
        for c in *calls {
            result = add(&mut w, c);
            if result.is_err() {
                break;
            }
        }
        let msg = result.expect_err(&format!("{calls:?}")).to_string();
        assert!(msg.contains(a) && msg.contains(b), "{calls:?}: {msg}");
        // The writer stays usable after a rejected call.
        w.add("zz/z", &mut &b"z"[..]).unwrap();
        w.finish().unwrap();
    }
    // `pack_dir` checks a whole listing; this volume may not hold both names, so the
    // check itself is unit-tested in `writer.rs` (`fold_collisions_name_both_originals`).
}

#[test]
fn key_length_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let w = || ArchiveWriter::create(&tmp.path().join("k.corfs"), ci(4096)).unwrap();
    // At the root a mixed-case name of n bytes has a key of 2n + 2 bytes.
    let name4096 = format!("A{}", "a".repeat(2046));
    let mut ok = w();
    ok.add(&name4096, &mut &b"x"[..]).unwrap();
    // A lower-case name is stored once, plus 0xFE: 4094 bytes at the root fit.
    ok.add(&format!("b{}", "b".repeat(4093)), &mut &b"y"[..])
        .unwrap();
    ok.finish().unwrap();
    let a = Archive::open_mapped(&tmp.path().join("k.corfs")).unwrap();
    a.verify().unwrap();
    assert_eq!(
        a.get(&name4096.to_ascii_uppercase()).unwrap().as_deref(),
        Some(&b"x"[..])
    );
    assert_eq!(names(a.read_dir("").unwrap())[0], name4096);
    fs::remove_file(tmp.path().join("k.corfs")).unwrap();
    // "ab/" + 0x00 + 2046 + 0xFE + 2046 = 4097 bytes.
    let mut w2 = w();
    let msg = w2
        .add(&"c".repeat(4095), &mut &b"x"[..])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("too long"), "{msg}");
    let msg = w2
        .add(&format!("ab/A{}", "a".repeat(2045)), &mut &b"x"[..])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("4097") && msg.contains("too long"), "{msg}");
    // A directory whose own key is too long, below which the file's key would fit.
    let msg = w2
        .add(&format!("D{}/f", "d".repeat(2100)), &mut &b"x"[..])
        .unwrap_err()
        .to_string();
    assert!(msg.contains("too long"), "{msg}");
}

#[test]
fn unflagged_archives_stay_case_sensitive() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("u.corfs");
    write(
        &dst,
        WriteOptions::default(),
        &[
            file("README", "x"),
            file("Readme", "y"),
            file("Map/ROADS.SHP", "shp"),
        ],
    );
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    assert!(!a.header().unwrap().case_insensitive);
    assert_eq!(a.get("README").unwrap().as_deref(), Some(&b"x"[..]));
    assert_eq!(a.get("Readme").unwrap().as_deref(), Some(&b"y"[..]));
    assert_eq!(a.get("readme").unwrap(), None);
    assert_eq!(a.get("map/roads.shp").unwrap(), None);
    assert_eq!(a.stat("map").unwrap(), None);
    assert!(a.read_dir("MAP").unwrap().is_empty());
    assert!(
        all_keys(&fs::read(&dst).unwrap())
            .iter()
            .all(|k| !k.contains(&0xFE))
    );
}

#[test]
fn empty_archives_in_both_modes() {
    let tmp = tempfile::tempdir().unwrap();
    for case_insensitive in [false, true] {
        let dst = tmp.path().join(format!("{case_insensitive}.corfs"));
        let opts = WriteOptions {
            case_insensitive,
            ..Default::default()
        };
        ArchiveWriter::create(&dst, opts).unwrap().finish().unwrap();
        let a = Archive::open_mapped(&dst).unwrap();
        a.verify().unwrap();
        let r = Archive::open_remote(Mem::new(fs::read(&dst).unwrap()), RemoteOptions::default())
            .unwrap();
        for p in ["", "a", "A/b"] {
            assert_eq!(a.get(p).unwrap(), None);
            assert_eq!(r.get(p).unwrap(), None);
            assert!(a.open_file(p).unwrap().is_none());
            assert_eq!(a.stat(p).unwrap(), r.stat(p).unwrap());
            assert!(a.read_dir(p).unwrap().is_empty());
            assert!(r.read_dir(p).unwrap().is_empty());
        }
        assert_eq!(a.stat("").unwrap(), Some(Stat::Dir));
        assert!(a.entries().unwrap().next().unwrap().is_none());
        let out = tmp.path().join(format!("out-{case_insensitive}"));
        assert_eq!(extract(&a, &out).unwrap(), 0);
    }
}

/// A DFS over `read_dir` (what the CLI's remote `list` does) gets every spelling from
/// the parent listings, so it fetches each index block about once, not once per
/// directory.
#[test]
fn remote_full_listing_fetches_blocks_not_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let mut items = Vec::new();
    for i in 0..400 {
        items.push(file(&format!("Dir{i:03}/Sub/File.TXT"), ""));
    }
    let dst = tmp.path().join("l.corfs");
    write(&dst, ci(256), &items);
    let src = Mem::new(fs::read(&dst).unwrap());
    let a = Archive::open_remote(src.clone(), header_only()).unwrap();
    src.take();
    fn walk(a: &Archive, dir: &str, n: &mut usize) {
        for e in a.read_dir(dir).unwrap() {
            let p = if dir.is_empty() {
                e.name
            } else {
                format!("{dir}/{}", e.name)
            };
            match e.stat {
                Stat::Dir => walk(a, &p, n),
                Stat::File(_) => *n += 1,
            }
        }
    }
    let mut n = 0;
    walk(&a, "", &mut n);
    assert_eq!(n, 400);
    let fetches = src.take().len();
    let blocks = a.block_count().unwrap();
    eprintln!("full listing: {fetches} fetches, {blocks} blocks, 800 directories");
    assert!(fetches <= blocks, "{fetches} fetches for {blocks} blocks");
    assert!(blocks < 400, "{blocks}");
}

// ---------------------------------------------------------------------------
// Hand-crafted archives: `verify` catches every §6.4 invariant.

/// A CRC-correct archive with the given raw keys (sorted), one block, all-zero extents
/// for keys whose kind byte is 0xFF and one data byte for the others.
fn raw(keys: &[&[u8]], flag: bool) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    let mut block = TableBuilder::new();
    let mut files = 0;
    for k in keys {
        let is_dir = decode_key(k, flag, b"").is_ok_and(|d| d.kind == Kind::Dir)
            || (!k.contains(&0) && k.contains(&0xFF));
        let e = if is_dir {
            Extent::default()
        } else {
            out.push(b'x');
            files += 1;
            Extent {
                offset: out.len() as u64 - 1,
                length: 1,
                crc32c: crc32c(b"x"),
            }
        };
        block.push(k, e).unwrap();
    }
    let first = block.first_key().unwrap().to_vec();
    let bytes = block.finish();
    let mut root = TableBuilder::new();
    root.push(
        &first,
        Extent {
            offset: out.len() as u64,
            length: bytes.len() as u64,
            crc32c: crc32c(&bytes),
        },
    )
    .unwrap();
    out.extend_from_slice(&bytes);
    let root = root.finish();
    let root_ext = Extent {
        offset: out.len() as u64,
        length: root.len() as u64,
        crc32c: crc32c(&root),
    };
    out.extend_from_slice(&root);
    let h = Header {
        archive_length: out.len() as u64,
        file_count: files,
        root: root_ext,
        case_insensitive: flag,
    };
    out[..64].copy_from_slice(&h.encode());
    out
}

#[test]
fn verify_catches_each_invariant() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("h.corfs");
    let check = |keys: &[&[u8]], flag: bool, why: &str| {
        fs::write(&path, raw(keys, flag)).unwrap();
        let a = Archive::open_mapped(&path).unwrap();
        let err = a.verify().expect_err(why).to_string();
        assert!(err.contains(why), "{keys:?}: {err}");
        // Every read API copes without panicking or escaping.
        for p in ["", "a", "A", "map", "Map/b.txt"] {
            let _ = (a.get(p), a.stat(p), a.read_dir(p));
        }
        let mut e = a.entries().unwrap();
        while let Ok(Some(_)) = e.next() {}
        let out = tmp.path().join("out");
        let _ = extract(&a, &out);
        let _ = fs::remove_dir_all(&out);
    };
    // A well-formed one first, so the checks below fail for their own reason.
    fs::write(
        &path,
        raw(&[b"\0a\xfeA", b"map/\0b.txt\xfe", b"\xffmap\xfeMap"], true),
    )
    .unwrap();
    Archive::open_mapped(&path).unwrap().verify().unwrap();

    check(&[b"\0a\xfeA", b"\0a\xfea"], true, "spelling after 0xFE");
    check(&[b"\0a\xfe", b"\0a\xfeA"], true, "same path ignoring case");
    check(
        &[b"\0map\xfeMap", b"\xffmap\xfe"],
        true,
        "both a file and a directory",
    );
    check(&[b"map/\0b.txt\xfe"], true, "no directory entry");
    check(
        &[b"Map/\0b.txt\xfe", b"\xffmap\xfeMap"],
        true,
        "upper-case ASCII before 0xFE",
    );
    check(&[b"\0abc"], true, "no 0xFE");
    check(&[b"\0a\xfeb\xfe"], true, "spelling after 0xFE");
    check(&[b"\0ab\xfeA"], true, "spelling after 0xFE");
    check(&[b"\0ab\xfeab"], true, "spelling after 0xFE");
    check(&[b"\0ab\xfeAC"], true, "spelling after 0xFE");
    check(&[b"\0a\xfe"], false, "not UTF-8");
}

#[test]
fn unknown_flag_bits_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("f.corfs");
    let mut bytes = raw(&[b"\0a"], false);
    bytes[12] |= 2;
    let crc = crc32c(&bytes[..60]);
    bytes[60..64].copy_from_slice(&crc.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    match Archive::open_mapped(&path) {
        Err(Error::Format(FormatError::UnsupportedFlags(2))) => {}
        Err(e) => panic!("wrong error: {e:?}"),
        Ok(_) => panic!("unknown flag accepted"),
    }
    let msg = Archive::open_mapped(&path).err().unwrap().to_string();
    assert!(msg.contains("flags"), "{msg}");
    assert!(Archive::open_remote(Mem::new(bytes), RemoteOptions::default()).is_err());
}

/// Kind and length, the part of a `Stat` a model of the tree knows.
fn kl(s: Stat) -> (Kind, u64) {
    (s.kind(), s.len())
}
