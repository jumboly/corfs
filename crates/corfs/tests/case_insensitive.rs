//! Case-insensitive archives (spec §6.4): paths stored in ASCII lower case and looked
//! up in any ASCII case; everything else (non-ASCII letters, unflagged archives)
//! case-sensitive.

use corfs::remote::{RangeSource, RemoteOptions};
use corfs::{
    Archive, ArchiveWriter, Dedup, Entry, Error, FormatError, Stat, WriteOptions, extract,
    extract_dir, pack_dir,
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

/// `p` as a case-insensitive archive stores it (spec §6.4).
fn fold(p: &str) -> String {
    p.to_ascii_lowercase()
}

/// Writes `items` in the writer's order: the keys of the paths as stored (folded when
/// case is ignored), `path + "/"` for directories.
fn write(dst: &Path, opts: WriteOptions, items: &[Item]) {
    let stored = |p: &str| {
        if opts.case_insensitive {
            fold(p)
        } else {
            p.to_owned()
        }
    };
    let mut sorted: Vec<(Vec<u8>, &Item)> = items
        .iter()
        .map(|it| {
            let k = match &it.1 {
                Some(_) => entry_key(Kind::File, stored(&it.0).as_bytes()),
                None => format!("{}/", stored(&it.0)).into_bytes(),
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
fn any_case_finds_the_entry_and_everything_is_stored_in_lower_case() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("ci.corfs");
    write(&dst, ci(64), &sample());
    let local = Archive::open_mapped(&dst).unwrap();
    local.verify().unwrap();
    assert!(local.header().case_insensitive);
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
            // The stored path is the folded one, whatever the spelling asked.
            assert_eq!(local.stored_path(&q).unwrap(), Some(fold(p)), "{q}");
            assert_eq!(remote.stored_path(&q).unwrap(), Some(fold(p)), "{q}");
        }
    }
    for d in ["map", "MAP", "Map/OSAKA", "mAp/empty"] {
        assert_eq!(local.stat(d).unwrap(), Some(Stat::Dir), "{d}");
        assert_eq!(remote.stat(d).unwrap(), Some(Stat::Dir), "{d}");
        assert_eq!(local.stored_path(d).unwrap(), Some(fold(d)), "{d}");
        assert_eq!(
            local.read_dir(d).unwrap(),
            remote.read_dir(d).unwrap(),
            "{d}"
        );
    }
    assert_eq!(local.stored_path("").unwrap(), Some(String::new()));
    assert_eq!(local.stored_path("Map/Nowhere").unwrap(), None);
    // Listings give the stored names, in lower case, in byte order.
    assert_eq!(names(local.read_dir("MAP").unwrap()), ["empty", "osaka"]);
    assert_eq!(
        names(local.read_dir("map/osaka").unwrap()),
        ["roads.dbf", "roads.shp"]
    );
    assert_eq!(
        names(local.read_dir("").unwrap()),
        ["map.txt", "readme.md", "map", "É", "é", "日本"]
    );
    assert_eq!(names(local.read_dir("日本").unwrap()), ["Ａ.txt", "ａ.txt"]);
    // Non-ASCII stays case-sensitive, and is stored as given.
    assert_eq!(
        local.get("é/x").unwrap().as_deref(),
        Some(&b"e-acute lower"[..])
    );
    assert_eq!(
        local.get("É/X").unwrap().as_deref(),
        Some(&b"e-acute upper"[..])
    );
    assert_eq!(local.stored_path("É/X").unwrap().as_deref(), Some("É/x"));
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

    // The keys are those of the folded paths: no upper-case ASCII, nothing added.
    for k in all_keys(&bytes) {
        assert!(
            !k.iter().any(u8::is_ascii_uppercase),
            "{}",
            k.escape_ascii()
        );
        assert!(!k.contains(&0xFE), "{}", k.escape_ascii());
        decode_key(&k, true, b"").unwrap();
    }

    // Full paths from `entries` are the folded ones.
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
        .filter_map(|(p, d)| Some((fold(&p), d?)))
        .collect();
    assert_eq!(files, want);
    let want_dirs: BTreeSet<String> = ["map", "map/empty", "map/osaka", "É", "é", "日本"]
        .map(String::from)
        .into();
    assert_eq!(dirs, want_dirs);
    let mut sub = Vec::new();
    let mut e = local.entries_in("MAP/Osaka").unwrap();
    while let Some(entry) = e.next().unwrap() {
        if let Entry::File { path, .. } = entry {
            sub.push(path.to_owned());
        }
    }
    assert_eq!(sub, ["map/osaka/roads.dbf", "map/osaka/roads.shp"]);

    // Paging with a name in another spelling resumes at the same place.
    for (after, want) in [("ROADS.dbf", &["roads.shp"][..]), ("Roads.SHP", &[])] {
        let mut got = Vec::new();
        let _ = local.list("MAP/OSAKA", None, Some((after, Kind::File)), |n, _| {
            got.push(n.to_owned());
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(got, want, "{after}");
    }
    // An empty name: an error (no listing yields one, spec §6.5).
    let r = local.list("MAP/OSAKA", None, Some(("", Kind::File)), |_, _| {
        ControlFlow::<()>::Continue(())
    });
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn extract_writes_lower_case_names() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let files = [
        ("Docs/Guide.TXT", "guide"),
        ("Docs/sub/README", "readme"),
        ("Docs/sub/a", "a"),
        ("MiXeD/CaSe/File.Bin", "bin"),
        ("lower/x", "x"),
        ("Top.md", "top"),
        ("Ｆull/É.txt", "non-ascii"),
    ];
    for (p, d) in files {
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
    let mut want: Vec<_> = want.into_iter().map(|(p, d)| (fold(&p), d)).collect();
    want.sort();
    got.sort();
    assert_eq!(got, want);
    assert!(got.iter().any(|(p, _)| p == "mixed/case/file.bin"));
    assert!(got.iter().any(|(p, _)| p == "Ｆull/É.txt"));
    // A subtree given in any case.
    let sub = tmp.path().join("sub");
    extract_dir(&a, "DOCS/Sub", &sub).unwrap();
    let mut got = Vec::new();
    tree(&sub, "", &mut got);
    let names: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(names, ["a", "readme"]);
}

/// `Mem` with the first request of an open returning the header only: these archives
/// are smaller than that request (64 KiB) and would arrive whole, leaving no block to
/// fetch. A real source returns the whole prefix asked for; this one bends that on
/// purpose, in a way the reader accepts because it tells the object's length.
struct HeaderOnly(Mem);

impl RangeSource for HeaderOnly {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        self.0.read_range(offset, len)
    }

    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        self.0.read_range(0, max_len.min(64))
    }

    fn total_len(&self) -> Option<u64> {
        Some(self.0.0.0.len() as u64)
    }
}

/// With `block_size` 1 every key is the first of its block. Every entry is looked up
/// in several spellings, locally and remotely, with one block fetch per cold lookup.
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
                let fresh = Archive::open_remote(HeaderOnly(src.clone()), RemoteOptions::default())
                    .unwrap();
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
            let fresh =
                Archive::open_remote(HeaderOnly(src.clone()), RemoteOptions::default()).unwrap();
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
        // Listings in key order, which is byte order of the lower-case names.
        assert_eq!(
            names(local.read_dir("").unwrap()),
            ["a", "a-b", "a.b", "ab", "z", "x"]
        );
        assert_eq!(
            names(local.read_dir("X").unwrap()),
            ["a", "ab", "a.b", "ab-"]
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
    assert_eq!(a.header().root.offset, 64, "front root");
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
    // The order is that of the folded paths, not of the paths as given: `B` sorts
    // before `a` as given, after it folded.
    let mut w = ArchiveWriter::create(&tmp.path().join("o.corfs"), ci(64)).unwrap();
    w.add("a", &mut &b""[..]).unwrap();
    w.add("B", &mut &b""[..]).unwrap();
    let msg = w.add("a0", &mut &b""[..]).unwrap_err().to_string();
    assert!(msg.contains("out of order"), "{msg}");
}

/// Two inputs equal ignoring case cannot both be stored (spec §6.4): files, directories,
/// or one of each, whichever order and depth; the error names both as given.
#[test]
fn inputs_equal_ignoring_case_are_rejected() {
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
        (&["Map/x/1", "map/y/2"], "Map", "map"),
        (&["a/Map/x", "a/map/y"], "a/Map", "a/map"),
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
        assert!(msg.contains("ignoring case"), "{calls:?}: {msg}");
        // The writer stays usable after a rejected call.
        w.add("zz/z", &mut &b"z"[..]).unwrap();
        w.finish().unwrap();
        // Case-sensitive, the same calls are different paths.
        let items: Vec<Item> = calls
            .iter()
            .map(|c| match c.strip_suffix('/') {
                Some(d) => dir(d),
                None => file(c, "x"),
            })
            .collect();
        let cs = tmp.path().join(format!("cs{i}.corfs"));
        write(&cs, WriteOptions::default(), &items);
        Archive::open_mapped(&cs).unwrap().verify().unwrap();
    }
    // `pack_dir` checks a whole listing; this volume may not hold both names, so the
    // check itself is unit-tested in `pack.rs` (`collisions_name_both_originals`),
    // and through a container in the CLI's `--expand zip` tests.
}

/// Folding does not lengthen a path, so every valid path fits (no key over 4096 bytes).
#[test]
fn longest_paths_fit_ignoring_case() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("k.corfs");
    let mut w = ArchiveWriter::create(&dst, ci(4096)).unwrap();
    let long = format!("A{}", "a".repeat(4094));
    let deep = format!("B/{}", "C".repeat(4093));
    w.add(&long, &mut &b"x"[..]).unwrap();
    w.add(&deep, &mut &b"y"[..]).unwrap();
    w.finish().unwrap();
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    assert_eq!(
        a.get(&long.to_ascii_uppercase()).unwrap().as_deref(),
        Some(&b"x"[..])
    );
    assert_eq!(a.get(&fold(&deep)).unwrap().as_deref(), Some(&b"y"[..]));
    assert_eq!(names(a.read_dir("").unwrap())[0], fold(&long));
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
    assert!(!a.header().case_insensitive);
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
    let a = Archive::open_remote(HeaderOnly(src.clone()), RemoteOptions::default()).unwrap();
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
    let blocks = a.block_count();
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
        for p in ["", "a", "A", "map", "Map", "Map/b.txt"] {
            let _ = (a.get(p), a.stat(p), a.read_dir(p), a.stored_path(p));
        }
        let mut e = a.entries().unwrap();
        while let Ok(Some(_)) = e.next() {}
        let out = tmp.path().join("out");
        let _ = extract(&a, &out);
        let _ = fs::remove_dir_all(&out);
    };
    // A well-formed one first, so the checks below fail for their own reason.
    fs::write(&path, raw(&[b"\0a", b"map/\0b.txt", b"\xffmap"], true)).unwrap();
    Archive::open_mapped(&path).unwrap().verify().unwrap();

    // Upper-case ASCII in a name or a parent: only `verify` looks (spec §6.4).
    check(&[b"\0A"], true, "upper-case ASCII");
    check(&[b"Map/\0b.txt", b"\xffMap"], true, "upper-case ASCII");
    check(&[b"map/\0B.txt", b"\xffmap"], true, "upper-case ASCII");
    check(&[b"\0map", b"\xffmap"], true, "both a file and a directory");
    check(&[b"map/\0b.txt"], true, "no directory entry");
    // 0xFE, the earlier draft's name terminator, is invalid UTF-8 in either mode.
    check(&[b"\0a\xfe"], true, "not UTF-8");
    check(&[b"\0a\xfeb"], true, "not UTF-8");
    check(&[b"\0a\xfe"], false, "not UTF-8");
    // The same upper-case keys are fine without the flag.
    fs::write(&path, raw(&[b"Map/\0B.txt", b"\xffMap"], false)).unwrap();
    Archive::open_mapped(&path).unwrap().verify().unwrap();
}

/// A flagged archive whose keys hold upper case (not one a writer makes): the ordinary
/// reader does not look, so those entries are simply not found by any spelling, and
/// nothing panics.
#[test]
fn upper_case_keys_are_not_found_without_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("u.corfs");
    let bytes = raw(&[b"\0a", b"Map/\0B.txt", b"\xffMap"], true);
    fs::write(&path, &bytes).unwrap();
    let local = Archive::open_mapped(&path).unwrap();
    let remote = Archive::open_remote(Mem::new(bytes), RemoteOptions::default()).unwrap();
    for a in [&local, &remote] {
        assert_eq!(a.get("A").unwrap().as_deref(), Some(&b"x"[..]));
        for p in ["Map/B.txt", "map/b.txt", "MAP/B.TXT"] {
            assert_eq!(a.get(p).unwrap(), None, "{p}");
            assert_eq!(a.stored_path(p).unwrap(), None, "{p}");
        }
        assert_eq!(a.stat("Map").unwrap(), None);
        let _ = a.read_dir("");
        let _ = a.read_dir("Map");
    }
    assert!(local.verify().is_err());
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
