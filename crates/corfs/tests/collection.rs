//! CORFS collections (spec/collection.md): the reading rules of §7 at their boundaries,
//! the manifest's validation, errors of the archives it names, and collections read
//! every way (mapped, unmapped, through range requests) compared with a single
//! archive that holds the tree the rules say they show.

mod common;

use common::{Rng, Src, Tree, join, random_tree, swap_case, write_tree};
use corfs::collection::{Manifest, resolve_url};
use corfs::remote::{RangeSource, RemoteOptions};
use corfs::{Archive, Error, FormatError, Kind, Result, Stat, WriteOptions, merge, pack_dir};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

// ---- Building archives and manifests --------------------------------------------------

/// An archive written for a test, and what its row says about it.
#[derive(Debug, Clone)]
struct Packed {
    name: String,
    size: u64,
    crc: u32,
}

/// Packs `t` into `dir/name` (`name` may have `/`), with small index blocks unless
/// `block_size` says otherwise, so that listings and lookups cross block boundaries.
fn pack_tree(dir: &Path, name: &str, t: &Tree, ci: bool, block_size: usize) -> Packed {
    let src = dir.join(format!("{}.src", name.replace('/', "_")));
    write_tree(&src, t);
    let out = dir.join(name);
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    let opts = WriteOptions {
        case_insensitive: ci,
        block_size,
        ..Default::default()
    };
    pack_dir(&src, &out, opts).unwrap();
    fs::remove_dir_all(&src).unwrap();
    let h = *Archive::open_mapped(&out).unwrap().header().unwrap();
    Packed {
        name: name.into(),
        size: h.archive_length,
        crc: h.root.crc32c,
    }
}

/// A tree from `(path, contents)`, `None` for a directory; ancestors are added.
fn tree(entries: &[(&str, Option<&str>)]) -> Tree {
    let mut t = Tree::new();
    for (p, v) in entries {
        t.insert((*p).into(), v.map(|s| s.as_bytes().to_vec()));
        with_parents(&mut t, p);
    }
    t
}

fn with_parents(t: &mut Tree, path: &str) {
    let mut p = path;
    while let Some((parent, _)) = p.rsplit_once('/') {
        t.insert(parent.to_owned(), None);
        p = parent;
    }
}

fn json_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A manifest of `rows`. Ignoring case, row paths are written in lower case, as
/// `corfs collection create` writes them, since a case-insensitive collection does not
/// allow upper case in them (spec/collection.md §6).
fn manifest(ci: bool, rows: &[(&str, &Packed)]) -> String {
    let rows: Vec<String> = rows
        .iter()
        .map(|(p, a)| {
            let p = if ci {
                p.to_ascii_lowercase()
            } else {
                (*p).to_owned()
            };
            format!(
                r#"{{"path": {}, "archive": "{}", "size": {}, "root_crc32c": {}}}"#,
                json_str(&p),
                a.name,
                a.size,
                a.crc
            )
        })
        .collect();
    format!(
        "{{\"format\": \"corfs-collection\", \"version\": 1, \"case_insensitive\": {ci},\n \"rows\": [\n  {}\n]}}\n",
        rows.join(",\n  ")
    )
}

fn write_manifest(dir: &Path, name: &str, text: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, text).unwrap();
    p
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Mapped,
    Unmapped,
    Remote,
}

const MODES: [Mode; 3] = [Mode::Mapped, Mode::Unmapped, Mode::Remote];

/// Counts the requests and bytes of every archive of a remote collection.
#[derive(Clone, Default)]
struct Counter {
    requests: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
}

impl Counter {
    fn take(&self) -> (u64, u64) {
        (
            self.requests.swap(0, Ordering::SeqCst),
            self.bytes.swap(0, Ordering::SeqCst),
        )
    }
}

struct Counted(Src, Counter);

impl RangeSource for Counted {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.1.requests.fetch_add(1, Ordering::SeqCst);
        self.1.bytes.fetch_add(len, Ordering::SeqCst);
        self.0.read_range(offset, len)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        let v = self.0.read_prefix(max_len)?;
        self.1.requests.fetch_add(1, Ordering::SeqCst);
        self.1.bytes.fetch_add(v.len() as u64, Ordering::SeqCst);
        Ok(v)
    }
}

/// A remote collection over the files of `dir`, counted.
fn open_remote(dir: &Path, manifest: &Path, opts: RemoteOptions) -> (Archive, Counter) {
    let text = fs::read(manifest).unwrap();
    let c = Counter::default();
    let (d, c2) = (dir.to_owned(), c.clone());
    let a = Archive::open_collection_remote(
        &text,
        move |r| Ok(Counted(Src::new(fs::read(d.join(r))?), c2.clone())),
        opts,
    )
    .unwrap();
    (a, c)
}

fn open(manifest: &Path, mode: Mode) -> Archive {
    match mode {
        Mode::Mapped => Archive::open_collection_mapped(manifest).unwrap(),
        Mode::Unmapped => Archive::open_collection_unmapped(manifest).unwrap(),
        Mode::Remote => {
            let dir = manifest.parent().unwrap();
            open_remote(dir, manifest, RemoteOptions::for_collection()).0
        }
    }
}

/// [`open`] keeping at most `max` archives open.
fn open_max(manifest: &Path, mode: Mode, max: usize) -> Archive {
    let opts = RemoteOptions {
        max_open_archives: max,
        ..RemoteOptions::for_collection()
    };
    match mode {
        Mode::Mapped => Archive::open_collection_mapped_with(manifest, max).unwrap(),
        Mode::Unmapped => Archive::open_collection_unmapped_with(manifest, opts).unwrap(),
        Mode::Remote => open_remote(manifest.parent().unwrap(), manifest, opts).0,
    }
}

// ---- Comparing a collection with an archive ---------------------------------------------

/// What a lookup says, without where the file lies in its archive.
fn stat_of(a: &Archive, p: &str) -> Option<(Kind, u64, u32)> {
    a.stat(p).unwrap().map(|s| match s {
        Stat::File(e) => (Kind::File, e.length, e.crc32c),
        Stat::Dir => (Kind::Dir, 0, 0),
    })
}

type Listing = Vec<(String, Kind, u64, u32)>;

fn listing(a: &Archive, dir: &str, kinds: Option<Kind>, after: Option<(&str, Kind)>) -> Listing {
    let mut out = Vec::new();
    let flow = a
        .list(dir, kinds, after, |name, s| {
            out.push(match s {
                Stat::File(e) => (name.to_owned(), Kind::File, e.length, e.crc32c),
                Stat::Dir => (name.to_owned(), Kind::Dir, 0, 0),
            });
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    assert!(flow.is_continue());
    out
}

/// The listing read two entries at a time, stopping and resuming with `after`.
fn paged(a: &Archive, dir: &str, kinds: Option<Kind>) -> Listing {
    let mut out: Listing = Vec::new();
    loop {
        let last = out.last().map(|(n, k, _, _)| (n.clone(), *k));
        let mut page = Vec::new();
        // Stopping after two is the point; the flow says nothing more.
        let _stopped = a
            .list(
                dir,
                kinds,
                last.as_ref().map(|(n, k)| (n.as_str(), *k)),
                |name, s| {
                    page.push(match s {
                        Stat::File(e) => (name.to_owned(), Kind::File, e.length, e.crc32c),
                        Stat::Dir => (name.to_owned(), Kind::Dir, 0, 0),
                    });
                    if page.len() == 2 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            )
            .unwrap();
        if page.is_empty() {
            return out;
        }
        out.extend(page);
    }
}

fn read_all(a: &Archive, p: &str) -> Option<Vec<u8>> {
    let mut f = a.open_file(p).unwrap()?;
    let mut v = Vec::new();
    f.read_to_end(&mut v).unwrap();
    // A read at an offset, which a remote file serves with a request of its own.
    if v.len() > 3 {
        let mut b = [0; 2];
        assert_eq!(f.read_at(1, &mut b).unwrap(), 2);
        assert_eq!(&b, &v[1..3]);
    }
    Some(v)
}

/// Every lookup and listing of `got` agrees with `want` on `paths` and `dirs`.
fn same(want: &Archive, got: &Archive, paths: &[String], dirs: &[String], what: &str) {
    for p in paths {
        assert_eq!(stat_of(got, p), stat_of(want, p), "{what}: stat {p:?}");
        assert_eq!(
            got.get(p).unwrap().map(|c| c.into_owned()),
            want.get(p).unwrap().map(|c| c.into_owned()),
            "{what}: get {p:?}"
        );
        assert_eq!(
            got.stored_path(p).unwrap(),
            want.stored_path(p).unwrap(),
            "{what}: stored_path {p:?}"
        );
        assert_eq!(
            read_all(got, p),
            read_all(want, p),
            "{what}: open_file {p:?}"
        );
    }
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let many = |a: &Archive| -> Vec<Option<Vec<u8>>> {
        let got = a.get_many(&refs).unwrap();
        got.into_iter().map(|d| d.map(|c| c.into_owned())).collect()
    };
    assert_eq!(many(got), many(want), "{what}: get_many");
    for d in dirs {
        if !d.is_empty() && corfs_core::validate_path(d.as_bytes()).is_err() {
            assert!(
                got.read_dir(d).is_err(),
                "{what}: read_dir {d:?} is an error"
            );
            continue;
        }
        let full = listing(want, d, None, None);
        assert_eq!(listing(got, d, None, None), full, "{what}: list {d:?}");
        let names: Vec<_> = got
            .read_dir(d)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        let want_names: Vec<_> = full.iter().map(|e| e.0.clone()).collect();
        assert_eq!(names, want_names, "{what}: read_dir {d:?}");
        for kinds in [None, Some(Kind::File), Some(Kind::Dir)] {
            assert_eq!(
                listing(got, d, kinds, None),
                listing(want, d, kinds, None),
                "{what}: list {d:?} {kinds:?}"
            );
            assert_eq!(
                paged(got, d, kinds),
                listing(want, d, kinds, None),
                "{what}: paged {d:?}"
            );
            // After each entry, and after names that are not there (in both kinds).
            let mut afters: Vec<(String, Kind)> = full.iter().map(|e| (e.0.clone(), e.1)).collect();
            for n in ["a", "A", "m", "zz", "\u{65e5}"] {
                afters.push((n.into(), Kind::File));
                afters.push((n.into(), Kind::Dir));
            }
            for (n, k) in &afters {
                assert_eq!(
                    listing(got, d, kinds, Some((n, *k))),
                    listing(want, d, kinds, Some((n, *k))),
                    "{what}: list {d:?} {kinds:?} after {n:?} {k:?}"
                );
            }
        }
    }
}

/// Paths to probe: every path of the trees, in both cases, children that are not
/// there, and paths no archive can hold.
fn probes(trees: &[&Tree]) -> (Vec<String>, Vec<String>) {
    let mut paths = vec![String::new()];
    let mut dirs = vec![String::new()];
    for t in trees {
        for (p, v) in t.iter() {
            paths.push(p.clone());
            paths.push(swap_case(p));
            paths.push(format!("{p}x"));
            paths.push(join(p, "zz"));
            if v.is_none() {
                dirs.push(p.clone());
                dirs.push(swap_case(p));
            }
        }
    }
    paths.extend(["/a", "a//b", "a/", "..", "Deep/./d0"].map(String::from));
    dirs.extend(["a//b", "/x"].map(String::from));
    paths.sort();
    paths.dedup();
    dirs.sort();
    dirs.dedup();
    (paths, dirs)
}

// ---- The rules of §7 at their boundaries -----------------------------------------------

/// Rows that do not overlap: two rows share an archive (twice), one row's archive
/// lacks its own path, and one holds a file at its row's path. Two archives also hold
/// entries outside their rows (invalid, spec/collection.md §6, but read here to show
/// that the rules never reach them). Each answer is what spec §7 says.
fn boundary_collection(dir: &Path, ci: bool) -> PathBuf {
    // Two rows: `map/kinki/kyoto` and `map/kinki/osakax`.
    let kansai = pack_tree(
        dir,
        "kansai.corfs",
        &tree(&[
            ("map/kinki/kyoto/roads.shp", Some("kyoto")),
            ("map/kinki/osakax/f", Some("not under osaka")),
        ]),
        ci,
        200,
    );
    let osaka = pack_tree(
        dir,
        "osaka-v2.corfs",
        &tree(&[
            ("map/kinki/osaka/roads.shp", Some("new roads")),
            ("map/kinki/osaka/rail.shp", Some("rail")),
            ("map/kinki/osaka/sub/x", Some("x")),
            // Outside its row (under another archive's row): never read.
            ("map/kinki/kyoto/extra.shp", Some("invisible")),
        ]),
        ci,
        200,
    );
    // One archive for two regions (as after merging them).
    let tiles = pack_tree(
        dir,
        "v2/tiles-14.corfs",
        &tree(&[
            ("tiles/14/56/a.png", Some("56a")),
            ("tiles/14/57/b.png", Some("57b")),
            // No row covers it: never read.
            ("tiles/14/58/c.png", Some("58 has no row")),
        ]),
        ci,
        200,
    );
    // Holds nothing at all.
    let empty = pack_tree(dir, "empty.corfs", &tree(&[]), ci, 200);
    // A file where its row puts a directory (invalid, §6).
    let file_row = pack_tree(
        dir,
        "file-row.corfs",
        &tree(&[("tiles/16", Some("a file at the row's path"))]),
        ci,
        200,
    );
    let text = manifest(
        ci,
        &[
            ("tiles/14/57", &tiles),
            ("map/kinki/kyoto", &kansai),
            ("map/kinki/osaka", &osaka),
            ("tiles/14/56", &tiles),
            ("tiles/15/1", &empty),
            ("map/kinki/osakax", &kansai),
            ("tiles/16", &file_row),
        ],
    );
    write_manifest(dir, "m.corfs.json", &text)
}

fn names(a: &Archive, dir: &str) -> Vec<String> {
    a.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|e| format!("{}{}", e.name, if e.stat == Stat::Dir { "/" } else { "" }))
        .collect()
}

#[test]
fn rules_at_their_boundaries() {
    let tmp = tempfile::tempdir().unwrap();
    let m = boundary_collection(tmp.path(), false);
    for mode in MODES {
        let a = open(&m, mode);
        let what = format!("{mode:?}");
        let get = |p: &str| {
            a.get(p)
                .unwrap()
                .map(|c| String::from_utf8(c.into_owned()).unwrap())
        };
        assert!(!a.can_scan(), "{what}");
        assert_eq!(a.is_mapped(), mode == Mode::Mapped, "{what}");
        assert_eq!(a.collection_rows(), Some(7));
        assert_eq!(
            (a.header(), a.file_count(), a.block_count()),
            (None, None, None)
        );
        // A row reads its archive only.
        assert_eq!(
            get("map/kinki/osaka/roads.shp").as_deref(),
            Some("new roads")
        );
        assert_eq!(get("map/kinki/osaka/rail.shp").as_deref(), Some("rail"));
        assert_eq!(get("map/kinki/osaka/old.shp"), None, "{what}");
        // Another row's archive answers below that row; the osaka archive's entry
        // there is not seen.
        assert_eq!(get("map/kinki/kyoto/roads.shp").as_deref(), Some("kyoto"));
        assert_eq!(get("map/kinki/kyoto/extra.shp"), None);
        // `map/kinki/osaka` does not cover `map/kinki/osakax`.
        assert_eq!(
            get("map/kinki/osakax/f").as_deref(),
            Some("not under osaka")
        );
        // A row path that is a file in its archive is a directory, and empty.
        assert_eq!(a.stat("tiles/16").unwrap(), Some(Stat::Dir));
        assert_eq!(get("tiles/16"), None);
        assert!(a.open_file("tiles/16").unwrap().is_none());
        assert_eq!(names(&a, "tiles/16"), Vec::<String>::new());
        // Two rows, one archive: each reads what it covers; the third region has no
        // row, so nothing is there, though the archive holds it.
        assert_eq!(get("tiles/14/56/a.png").as_deref(), Some("56a"));
        assert_eq!(get("tiles/14/57/b.png").as_deref(), Some("57b"));
        assert_eq!(get("tiles/14/58/c.png"), None);
        assert_eq!(a.stat("tiles/14/58").unwrap(), None);
        // A row whose archive lacks its path: an empty directory.
        assert_eq!(a.stat("tiles/15/1").unwrap(), Some(Stat::Dir));
        assert_eq!(a.stat("tiles/15").unwrap(), Some(Stat::Dir));
        assert_eq!(names(&a, "tiles/15/1"), Vec::<String>::new());
        // Paths no row covers and the rows do not make are not there.
        assert_eq!(a.stat("other").unwrap(), None);
        assert_eq!(a.stat("map/kinki/nara").unwrap(), None);
        // Listings: above the rows the names they make, all directories; at or below a
        // row its archive's.
        assert_eq!(names(&a, ""), ["map/", "tiles/"]);
        assert_eq!(names(&a, "tiles"), ["14/", "15/", "16/"]);
        assert_eq!(names(&a, "tiles/14"), ["56/", "57/"]);
        assert_eq!(names(&a, "map/kinki"), ["kyoto/", "osaka/", "osakax/"]);
        assert_eq!(
            names(&a, "map/kinki/osaka"),
            ["rail.shp", "roads.shp", "sub/"]
        );
        assert_eq!(names(&a, "tiles/14/56"), ["a.png"]);
        // Kinds and resuming, over the rows' names and over an archive's.
        let l = |dir, kinds, after| -> Vec<String> {
            listing(&a, dir, kinds, after)
                .into_iter()
                .map(|e| e.0)
                .collect()
        };
        assert_eq!(l("tiles", Some(Kind::File), None), Vec::<String>::new());
        assert_eq!(
            l("tiles", Some(Kind::Dir), Some(("14", Kind::Dir))),
            ["15", "16"]
        );
        assert_eq!(l("tiles", None, Some(("15", Kind::Dir))), ["16"]);
        assert_eq!(
            l("tiles", None, Some(("zz", Kind::File))),
            ["14", "15", "16"]
        );
        assert_eq!(
            l("map/kinki/osaka", None, Some(("rail.shp", Kind::File))),
            ["roads.shp", "sub"]
        );
        assert_eq!(l("map/kinki/osaka", Some(Kind::Dir), None), ["sub"]);
        assert_eq!(
            l("map/kinki", Some(Kind::Dir), Some(("n", Kind::Dir))),
            ["osaka", "osakax"]
        );
        // Not a directory, or no such path: nothing to list.
        assert_eq!(names(&a, "map/kinki/osaka/rail.shp"), Vec::<String>::new());
        assert_eq!(names(&a, "nowhere"), Vec::<String>::new());
        assert!(a.read_dir("a//b").is_err());
        // Resuming after an empty name (spec/format.md §6.5).
        let r = a.list("", None, Some(("", Kind::Dir)), |_, _| {
            ControlFlow::<()>::Continue(())
        });
        assert!(
            matches!(r, Err(Error::Format(FormatError::InvalidPath(_)))),
            "{r:?}"
        );
        // Paths no archive can hold are simply not there.
        for p in ["/map", "map//kinki", "map/", "map/./kinki"] {
            assert_eq!(a.stat(p).unwrap(), None, "{p}");
        }
        assert_eq!(
            a.stored_path("map/kinki").unwrap().as_deref(),
            Some("map/kinki")
        );
        // Whole-archive operations are not offered.
        assert!(matches!(a.entries(), Err(Error::Unsupported(_))));
        assert!(matches!(a.verify(), Err(Error::Unsupported(_))));
        let out = tmp.path().join("out");
        assert!(matches!(
            corfs::extract(&a, &out),
            Err(Error::Unsupported(_))
        ));
        assert!(!out.exists());
        // get_many routes each path to its archive, in the caller's order.
        let got: Vec<_> = a
            .get_many(&[
                "tiles/14/57/b.png",
                "tiles/14",
                "map/kinki/kyoto/roads.shp",
                "x",
                "tiles/14/56/a.png",
            ])
            .unwrap()
            .into_iter()
            .map(|d| d.map(|c| c.into_owned()))
            .collect();
        let want: Vec<Option<Vec<u8>>> = vec![
            Some(b"57b".to_vec()),
            None,
            Some(b"kyoto".to_vec()),
            None,
            Some(b"56a".to_vec()),
        ];
        assert_eq!(got, want);
    }
}

/// Without a root row, uncovered paths are not there, the rows' ancestors are, and
/// neither reads an archive; a collection without rows is an empty root.
#[test]
fn no_root_row_and_no_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let r = pack_tree(
        tmp.path(),
        "r.corfs",
        &tree(&[
            ("tiles/14/56/25/1/2.png", Some("t")),
            ("readme.txt", Some("x")),
        ]),
        false,
        200,
    );
    let m = write_manifest(
        tmp.path(),
        "m.corfs.json",
        &manifest(false, &[("tiles/14/56/25", &r)]),
    );
    let (a, c) = open_remote(tmp.path(), &m, RemoteOptions::for_collection());
    assert_eq!(c.take(), (0, 0), "open reads no archive");
    assert_eq!(a.stat("readme.txt").unwrap(), None);
    assert_eq!(a.stat("tiles/14/57/25/1/2.png").unwrap(), None);
    assert_eq!(a.stat("tiles/14").unwrap(), Some(Stat::Dir));
    assert_eq!(names(&a, ""), ["tiles/"]);
    assert_eq!(names(&a, "tiles/14"), ["56/"]);
    assert_eq!(c.take(), (0, 0), "answered by the manifest alone");
    assert_eq!(
        a.get("tiles/14/56/25/1/2.png").unwrap().as_deref(),
        Some(&b"t"[..])
    );
    assert_eq!(names(&a, "tiles/14/56/25/1"), ["2.png"]);

    let m = write_manifest(tmp.path(), "empty.corfs.json", &manifest(true, &[]));
    for mode in MODES {
        let a = open(&m, mode);
        assert_eq!(a.stat("").unwrap(), Some(Stat::Dir));
        assert_eq!(a.stat("a").unwrap(), None);
        assert!(a.read_dir("").unwrap().is_empty());
        assert!(a.is_case_insensitive());
        assert_eq!(a.collection_rows(), Some(0));
    }
}

/// Case-insensitive collections fold the paths they are given, once, and answer with
/// the stored (lower-case) names, whatever spelling the inputs of the archives had.
#[test]
fn case_insensitive_paths_are_lower_case() {
    let tmp = tempfile::tempdir().unwrap();
    let old = pack_tree(
        tmp.path(),
        "old.corfs",
        &tree(&[
            // One spelling of the directory: on a file system that tells case apart, two
            // spellings are two directories, which the writer rightly refuses.
            ("TILES/13/Old.png", Some("old")),
            ("TILES/13/x.TXT", Some("x")),
        ]),
        true,
        200,
    );
    let region = pack_tree(
        tmp.path(),
        "region.corfs",
        &tree(&[
            ("tiles/14/56/A.png", Some("a")),
            ("tiles/14/56/Sub/B.png", Some("b")),
        ]),
        true,
        200,
    );
    let m = write_manifest(
        tmp.path(),
        "m.corfs.json",
        &manifest(true, &[("Tiles/13", &old), ("tiles/14/56", &region)]),
    );
    for mode in MODES {
        let a = open(&m, mode);
        assert_eq!(names(&a, ""), ["tiles/"]);
        assert_eq!(names(&a, "TILES"), ["13/", "14/"]);
        assert_eq!(names(&a, "Tiles/14"), ["56/"]);
        assert_eq!(names(&a, "tiles/13"), ["old.png", "x.txt"]);
        assert_eq!(names(&a, "tiles/14/56"), ["a.png", "sub/"]);
        let sp = |p: &str| a.stored_path(p).unwrap();
        assert_eq!(
            sp("Tiles/14/56/SUB/b.PNG").as_deref(),
            Some("tiles/14/56/sub/b.png")
        );
        assert_eq!(sp("TILES/14/56").as_deref(), Some("tiles/14/56"));
        assert_eq!(sp("tiles/13/X.txt").as_deref(), Some("tiles/13/x.txt"));
        assert_eq!(sp("tiles/13/OLD.png").as_deref(), Some("tiles/13/old.png"));
        assert_eq!(sp("tiles/14/56/none"), None);
        assert_eq!(
            a.get("TILES/14/56/a.png").unwrap().as_deref(),
            Some(&b"a"[..])
        );
        // Resuming after a name in another case skips it, in an archive's listing and
        // in the rows' names.
        let l = |dir, after| -> Vec<String> {
            listing(&a, dir, None, Some(after))
                .into_iter()
                .map(|e| e.0)
                .collect()
        };
        assert_eq!(l("TILES/13", ("OLD.PNG", Kind::File)), ["x.txt"]);
        assert_eq!(l("Tiles", ("13", Kind::Dir)), ["14"]);
        assert_eq!(l("tiles/14/56", ("A.PNG", Kind::File)), ["sub"]);
    }
}

// ---- Collections compared with single archives -----------------------------------------

/// Every path of `t` covered by `p` (on component boundaries), with `p`'s ancestors.
fn subtree(t: &Tree, p: &str, ci: bool) -> Tree {
    let mut out = Tree::new();
    for (q, v) in t {
        if covers(p, q, ci) {
            out.insert(q.clone(), v.clone());
        }
    }
    with_parents(&mut out, p);
    if !p.is_empty() {
        out.entry(p.to_owned()).or_insert(None);
    }
    out
}

fn covers(p: &str, q: &str, ci: bool) -> bool {
    let (p, q) = if ci {
        (p.to_ascii_lowercase(), q.to_ascii_lowercase())
    } else {
        (p.to_owned(), q.to_owned())
    };
    p.is_empty() || q == p || q.starts_with(&format!("{p}/"))
}

/// Random rows that do not overlap: the root alone, or directories none of which
/// covers another (paths compared as the collection compares them).
fn random_rows(t: &Tree, rng: &mut Rng, ci: bool) -> Vec<String> {
    if rng.below(4) == 0 {
        return vec![String::new()];
    }
    let dirs: Vec<&String> = t
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(p, _)| p)
        .collect();
    let mut rows: Vec<String> = Vec::new();
    for _ in 0..1 + rng.below(4) {
        let d = dirs[rng.below(dirs.len())].clone();
        if !rows.iter().any(|r| covers(r, &d, ci) || covers(&d, r, ci)) {
            rows.push(d);
        }
    }
    rows
}

/// The tree a collection of `rows` over `t` shows: every path of `t` the rows cover,
/// and the rows' paths and their ancestors as directories.
fn shown(t: &Tree, rows: &[String], ci: bool) -> Tree {
    let mut out = Tree::new();
    for r in rows {
        out.extend(subtree(t, r, ci));
    }
    out
}

/// A random tree split into random rows that do not overlap, grouped into archives
/// (some archives hold several rows' subtrees), reads exactly as the part of the tree
/// the rows cover packed whole, every way it can be opened.
#[test]
fn split_collections_read_as_the_covered_tree() {
    for seed in 0..12u64 {
        let ci = seed % 2 == 1;
        let t = random_tree(seed);
        let mut rng = Rng::new(seed + 7);
        let tmp = tempfile::tempdir().unwrap();
        let rows = random_rows(&t, &mut rng, ci);
        let groups = 1 + rng.below(rows.len());
        let mut contents: Vec<Tree> = vec![Tree::new(); groups];
        let mut of_row = Vec::new();
        for r in &rows {
            let g = rng.below(groups);
            contents[g].extend(subtree(&t, r, ci));
            of_row.push(g);
        }
        let packed: Vec<Packed> = contents
            .iter()
            .enumerate()
            .map(|(g, c)| pack_tree(tmp.path(), &format!("p/{g}.corfs"), c, ci, 150 + 50 * g))
            .collect();
        let row_refs: Vec<(&str, &Packed)> = rows
            .iter()
            .zip(&of_row)
            .map(|(r, &g)| (r.as_str(), &packed[g]))
            .collect();
        let text = manifest(ci, &row_refs);
        let m = write_manifest(tmp.path(), "m.corfs.json", &text);
        // Every archive a row names holds what its rows cover and nothing else (§6).
        let parsed = Manifest::parse(text.as_bytes()).unwrap();
        for &g in &of_row {
            let p = &packed[g];
            let a = Archive::open_mapped(&tmp.path().join(&p.name)).unwrap();
            assert_eq!(
                parsed.out_of_place(&p.name, &a, 10).unwrap(),
                Vec::<String>::new(),
                "seed {seed} {}",
                p.name
            );
        }
        let want = pack_tree(tmp.path(), "want.corfs", &shown(&t, &rows, ci), ci, 200);
        let want = Archive::open_mapped(&tmp.path().join(&want.name)).unwrap();
        let (paths, dirs) = probes(&[&t]);
        // Also with 1 and 2 archives kept open, so that (with more archives than that)
        // archives are closed and opened again throughout.
        for (mode, max) in MODES
            .into_iter()
            .flat_map(|m| [(m, None), (m, Some(1)), (m, Some(2))])
        {
            let a = match max {
                Some(n) => open_max(&m, mode, n),
                None => open(&m, mode),
            };
            let distinct = of_row
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            let kept = max.is_none_or(|n| distinct <= n);
            assert_eq!(a.get_borrows(), mode == Mode::Mapped && kept);
            same(
                &want,
                &a,
                &paths,
                &dirs,
                &format!("seed {seed} {mode:?} max {max:?} rows {rows:?}"),
            );
        }
    }
}

/// Replacing a row's archive with a new one, by a new manifest (spec §9, §11.1): the
/// row shows the new archive only (what the old one had and the new one lacks is
/// gone), the other rows are unchanged. The expected trees are built here directly.
#[test]
fn replacing_a_rows_archive() {
    for seed in 0..8u64 {
        let ci = seed % 2 == 0;
        let old = random_tree(seed);
        let mut rng = Rng::new(seed + 99);
        let tmp = tempfile::tempdir().unwrap();
        let rows = random_rows(&old, &mut rng, ci);
        let packed: Vec<Packed> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                pack_tree(
                    tmp.path(),
                    &format!("r{i}-v1.corfs"),
                    &subtree(&old, r, ci),
                    ci,
                    200,
                )
            })
            .collect();
        // The new contents of one row (full paths), or nothing at all for an empty one.
        let at = rng.below(rows.len());
        let at_path = rows[at].clone();
        let mut new_region = Tree::new();
        if seed % 4 != 3 {
            for (q, v) in random_tree(seed + 1000) {
                new_region.insert(join(&at_path, &q), v);
            }
            with_parents(&mut new_region, &join(&at_path, "x"));
        }
        let v2 = pack_tree(tmp.path(), "replaced-v2.corfs", &new_region, ci, 120);
        let text = |replaced: bool| -> String {
            let r: Vec<(&str, &Packed)> = rows
                .iter()
                .zip(&packed)
                .enumerate()
                .map(|(i, (r, p))| (r.as_str(), if replaced && i == at { &v2 } else { p }))
                .collect();
            manifest(ci, &r)
        };
        let m1 = write_manifest(tmp.path(), "v1.corfs.json", &text(false));
        let m2 = write_manifest(tmp.path(), "v2.corfs.json", &text(true));
        let before = shown(&old, &rows, ci);
        let mut after = before.clone();
        after.retain(|q, _| !covers(&at_path, q, ci));
        after.extend(subtree(&new_region, &at_path, ci));
        let pack_want = |name: &str, t: &Tree| {
            let p = pack_tree(tmp.path(), name, t, ci, 64 << 10);
            Archive::open_mapped(&tmp.path().join(&p.name)).unwrap()
        };
        let want1 = pack_want("want-v1.corfs", &before);
        let want2 = pack_want("want-v2.corfs", &after);
        let (paths, dirs) = probes(&[&old, &new_region]);
        for mode in MODES {
            let what = format!("seed {seed} {mode:?} row {at_path:?}");
            same(
                &want1,
                &open(&m1, mode),
                &paths,
                &dirs,
                &format!("{what} v1"),
            );
            same(
                &want2,
                &open(&m2, mode),
                &paths,
                &dirs,
                &format!("{what} v2"),
            );
        }
    }
}

/// Re-merging: two region archives joined with `merge`, and the rows pointed at the
/// result. Paths do not change, and neither does anything read.
#[test]
fn merging_regions_changes_nothing_read() {
    let tmp = tempfile::tempdir().unwrap();
    let mut a = Tree::new();
    let mut b = Tree::new();
    for x in 0..6 {
        for y in 0..5 {
            let png = |r: &str| {
                (
                    format!("tiles/14/{r}/25/{x}/{y}.png"),
                    Some(format!("{r}{x}{y}").into_bytes()),
                )
            };
            let (p, v) = png("56");
            with_parents(&mut a, &p);
            a.insert(p, v);
            let (p, v) = png("57");
            with_parents(&mut b, &p);
            b.insert(p, v);
        }
    }
    let ra = pack_tree(tmp.path(), "r-56-v1.corfs", &a, false, 300);
    let rb = pack_tree(tmp.path(), "r-57-v1.corfs", &b, false, 300);
    let merged_path = tmp.path().join("r-14-v2.corfs");
    let inputs = [tmp.path().join(&ra.name), tmp.path().join(&rb.name)];
    merge(&inputs, &merged_path, WriteOptions::default(), |_| {
        ControlFlow::Continue(())
    })
    .unwrap();
    let h = *Archive::open_mapped(&merged_path)
        .unwrap()
        .header()
        .unwrap();
    let merged = Packed {
        name: "r-14-v2.corfs".into(),
        size: h.archive_length,
        crc: h.root.crc32c,
    };
    let before = write_manifest(
        tmp.path(),
        "before.corfs.json",
        &manifest(false, &[("tiles/14/56/25", &ra), ("tiles/14/57/25", &rb)]),
    );
    let after = write_manifest(
        tmp.path(),
        "after.corfs.json",
        &manifest(
            false,
            &[("tiles/14/56/25", &merged), ("tiles/14/57/25", &merged)],
        ),
    );
    let (paths, dirs) = probes(&[&a, &b]);
    for mode in MODES {
        same(
            &open(&before, mode),
            &open(&after, mode),
            &paths,
            &dirs,
            &format!("{mode:?}"),
        );
    }
}

// ---- Entries outside the rows (spec/collection.md §6) -----------------------------------

/// The entries of `p`'s archive outside its rows in the manifest `text`, sorted.
fn out_of_place(dir: &Path, text: &str, p: &Packed) -> Vec<String> {
    let m = Manifest::parse(text.as_bytes()).unwrap();
    let a = Archive::open_mapped(&dir.join(&p.name)).unwrap();
    let mut found = m.out_of_place(&p.name, &a, 100).unwrap();
    found.sort();
    found
}

#[test]
fn out_of_place_finds_entries_outside_the_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let osaka = pack_tree(
        d,
        "osaka.corfs",
        &tree(&[
            ("map/kinki/osaka/roads.shp", Some("in its row")),
            ("map/kinki/osaka/sub/x", Some("in its row")),
            // No row covers these.
            ("readme.txt", Some("a file at the root")),
            ("map/index.txt", Some("a file above the row")),
            (
                "map/kanto/tokyo/x",
                Some("a directory not leading to the row"),
            ),
            ("map/kinki/osakax/f", Some("osaka does not cover osakax")),
            // Under the row of another archive.
            ("map/kinki/kyoto/extra.shp", Some("kyoto's")),
        ]),
        false,
        200,
    );
    let kyoto = pack_tree(
        d,
        "kyoto.corfs",
        &tree(&[("map/kinki/kyoto/roads.shp", Some("kyoto"))]),
        false,
        200,
    );
    let text = manifest(
        false,
        &[("map/kinki/osaka", &osaka), ("map/kinki/kyoto", &kyoto)],
    );
    // The topmost entry of each offending subtree.
    assert_eq!(
        out_of_place(d, &text, &osaka),
        [
            "map/index.txt",
            "map/kanto",
            "map/kinki/kyoto",
            "map/kinki/osakax",
            "readme.txt"
        ]
    );
    assert_eq!(out_of_place(d, &text, &kyoto), Vec::<String>::new());
    // At most `limit`, and at least one when there is any.
    let m = Manifest::parse(text.as_bytes()).unwrap();
    let a = Archive::open_mapped(&d.join(&osaka.name)).unwrap();
    assert_eq!(m.out_of_place(&osaka.name, &a, 2).unwrap().len(), 2);
    assert_eq!(m.out_of_place(&osaka.name, &a, 0).unwrap().len(), 1);
    // An archive the manifest does not name.
    assert!(matches!(
        m.out_of_place("none.corfs", &a, 5),
        Err(Error::Collection(_))
    ));
    // The same archive as the only, root row: everything in it is in its row.
    let root = manifest(false, &[("", &osaka)]);
    assert_eq!(out_of_place(d, &root, &osaka), Vec::<String>::new());
}

#[test]
fn out_of_place_a_file_at_a_row_path() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let a = pack_tree(
        d,
        "a.corfs",
        &tree(&[("d/b", Some("a file where the row puts a directory"))]),
        false,
        200,
    );
    let text = manifest(false, &[("d/b", &a)]);
    assert_eq!(out_of_place(d, &text, &a), ["d/b"]);
    // A directory at the row's path, even an empty one, and nothing at all are fine.
    let dir = pack_tree(d, "dir.corfs", &tree(&[("d/b", None)]), false, 200);
    let empty = pack_tree(d, "empty.corfs", &tree(&[]), false, 200);
    let text = manifest(false, &[("d/b", &dir), ("e", &empty)]);
    assert_eq!(out_of_place(d, &text, &dir), Vec::<String>::new());
    assert_eq!(out_of_place(d, &text, &empty), Vec::<String>::new());
}

#[test]
fn out_of_place_ignoring_case() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let region = pack_tree(
        d,
        "region.corfs",
        &tree(&[
            ("Tiles/14/y", Some("in its row")),
            ("Tiles/README", Some("above the row")),
        ]),
        true,
        200,
    );
    let text = manifest(true, &[("TILES/14", &region)]);
    assert_eq!(out_of_place(d, &text, &region), ["tiles/readme"]);
}

/// Spec §11.2: regions made apart (4 x 4 of them, so that they do not share a
/// directory of their own), joined by `merge` into one archive that 16 rows name.
/// Each archive holds only its rows, before and after, and reading does not change.
/// Naming the merged archive from 15 of the rows leaves the 16th region outside them.
#[test]
fn sixteen_rows_name_one_merged_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut rows = Vec::new();
    let mut parts = Vec::new();
    let mut all = Tree::new();
    for rx in 56..60 {
        for ry in 24..28 {
            let row = format!("tiles/14/{rx}/{ry}");
            let mut t = Tree::new();
            for x in 0..2 {
                for y in 0..2 {
                    let p = format!("{row}/{}/{}.png", rx * 256 + x, ry * 256 + y);
                    with_parents(&mut t, &p);
                    t.insert(p.clone(), Some(p.clone().into_bytes()));
                }
            }
            all.extend(t.clone());
            parts.push(pack_tree(d, &format!("r-{rx}-{ry}.corfs"), &t, false, 200));
            rows.push(row);
        }
    }
    let inputs: Vec<PathBuf> = parts.iter().map(|p| d.join(&p.name)).collect();
    let merged_path = d.join("r-14-v2.corfs");
    merge(&inputs, &merged_path, WriteOptions::default(), |_| {
        ControlFlow::Continue(())
    })
    .unwrap();
    let h = *Archive::open_mapped(&merged_path)
        .unwrap()
        .header()
        .unwrap();
    let merged = Packed {
        name: "r-14-v2.corfs".into(),
        size: h.archive_length,
        crc: h.root.crc32c,
    };
    let before_rows: Vec<(&str, &Packed)> = rows.iter().map(String::as_str).zip(&parts).collect();
    let after_rows: Vec<(&str, &Packed)> = rows.iter().map(|r| (r.as_str(), &merged)).collect();
    let before = manifest(false, &before_rows);
    let after = manifest(false, &after_rows);
    for p in &parts {
        assert_eq!(out_of_place(d, &before, p), Vec::<String>::new());
    }
    assert_eq!(out_of_place(d, &after, &merged), Vec::<String>::new());
    let fewer = manifest(false, &after_rows[..15]);
    assert_eq!(out_of_place(d, &fewer, &merged), ["tiles/14/59/27"]);

    let m1 = write_manifest(d, "before.corfs.json", &before);
    let m2 = write_manifest(d, "after.corfs.json", &after);
    let (paths, dirs) = probes(&[&all]);
    for mode in MODES {
        same(
            &open(&m1, mode),
            &open(&m2, mode),
            &paths,
            &dirs,
            &format!("{mode:?}"),
        );
    }
}

/// The check lists the directories above the archive's rows only: below its row it
/// reads nothing, however many blocks the row's subtree spans.
#[test]
fn out_of_place_reads_nothing_below_the_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let r = pack_tree(d, "r.corfs", &tiles(&["56"], 1), false, 200);
    let bytes = fs::read(d.join(&r.name)).unwrap();
    let blocks = common::blocks(&bytes).len();
    assert!(blocks > 30, "{blocks}");
    for (row, want) in [("tiles/14/56", 3), ("", 0)] {
        let c = Counter::default();
        let a = Archive::open_remote(
            Counted(Src::new(bytes.clone()), c.clone()),
            RemoteOptions::for_collection(),
        )
        .unwrap();
        c.take();
        let m = Manifest::parse(manifest(false, &[(row, &r)]).as_bytes()).unwrap();
        assert_eq!(
            m.out_of_place(&r.name, &a, 6).unwrap(),
            Vec::<String>::new()
        );
        let (requests, bytes) = c.take();
        println!(
            "out_of_place, row {row:?}: {requests} requests, {bytes} bytes, of {blocks} blocks"
        );
        assert!(requests <= want, "row {row:?}: {requests} requests");
    }
}

// ---- Archives that do not match the manifest -------------------------------------------

fn collection_error(e: Error) -> String {
    match e {
        Error::Collection(m) => m,
        e => panic!("expected a collection error, got {e:?}"),
    }
}

#[test]
fn archives_that_do_not_match_fail_on_first_use() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let good = pack_tree(d, "good.corfs", &tree(&[("g/f", Some("good"))]), false, 200);
    let other = pack_tree(
        d,
        "other.corfs",
        &tree(&[("o/f", Some("other"))]),
        false,
        200,
    );
    let ci = pack_tree(d, "ci.corfs", &tree(&[("c/f", Some("ci"))]), true, 200);
    fs::write(d.join("garbage.corfs"), vec![7u8; 100]).unwrap();
    let missing = Packed {
        name: "missing.corfs".into(),
        ..good.clone()
    };
    let wrong_size = Packed {
        size: other.size + 1,
        name: "other.corfs".into(),
        crc: other.crc,
    };
    let wrong_crc = Packed {
        crc: ci.crc ^ 1,
        name: "ci.corfs".into(),
        size: ci.size,
    };
    let garbage = Packed {
        name: "garbage.corfs".into(),
        size: 100,
        crc: 0,
    };
    let rows = [
        ("g", &good),
        ("m", &missing),
        ("o", &wrong_size),
        ("x", &wrong_crc),
        ("z", &garbage),
    ];
    let m = write_manifest(d, "m.corfs.json", &manifest(false, &rows));
    // `ci.corfs` with its real pins, in a case-sensitive collection.
    let mode_m = write_manifest(d, "mode.corfs.json", &manifest(false, &[("c", &ci)]));
    for mode in MODES {
        let a = open(&m, mode);
        let what = format!("{mode:?}");
        // What the manifest answers alone still works, and so does the good archive.
        assert_eq!(names(&a, ""), ["g/", "m/", "o/", "x/", "z/"], "{what}");
        assert_eq!(a.stat("m").unwrap(), Some(Stat::Dir));
        assert_eq!(a.get("g/f").unwrap().as_deref(), Some(&b"good"[..]));
        let e = collection_error(a.stat("m/f").unwrap_err());
        assert!(
            e.contains("missing.corfs") && e.contains("missing"),
            "{what}: {e}"
        );
        // Not cached as "absent": still an error, the same each time.
        assert!(a.read_dir("m").is_err(), "{what}");
        let e = collection_error(a.get("o/f").unwrap_err());
        assert!(
            e.contains("other.corfs") && e.contains("bytes"),
            "{what}: {e}"
        );
        let e = collection_error(a.stat("x/f").unwrap_err());
        assert!(
            e.contains("ci.corfs") && e.contains("CRC-32C"),
            "{what}: {e}"
        );
        match a.stat("z/f").unwrap_err() {
            Error::Corrupt { at, cause } => {
                assert_eq!(at, "garbage.corfs", "{what}");
                assert_eq!(cause, FormatError::BadMagic);
            }
            e => panic!("{what}: {e:?}"),
        }
        let e = collection_error(open(&mode_m, mode).stat("c/f").unwrap_err());
        assert!(e.contains("case-insensitive"), "{what}: {e}");
    }
    // A missing archive put in place later is opened on the next use.
    let a = open(&m, Mode::Mapped);
    assert!(a.stat("m/f").is_err());
    fs::copy(d.join("good.corfs"), d.join("missing.corfs")).unwrap();
    assert_eq!(a.stat("m/f").unwrap(), None, "opened now; it has no m/f");
    assert_eq!(a.stat("g/f").unwrap().map(|s| s.kind()), Some(Kind::File));
}

#[test]
fn opening_a_bad_manifest_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_manifest(
        tmp.path(),
        "m.corfs.json",
        "{\"format\": \"corfs-collection\"}",
    );
    for r in [
        Archive::open_collection_mapped(&p),
        Archive::open_collection_unmapped(&p),
    ] {
        assert!(matches!(r, Err(Error::Collection(_))));
    }
    let missing = tmp.path().join("none.corfs.json");
    match Archive::open_collection_mapped(&missing) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        _ => panic!("a missing manifest is an I/O error"),
    }
    let big = vec![b' '; (16 << 20) + 1];
    let p = tmp.path().join("big.corfs.json");
    fs::write(&p, big).unwrap();
    assert!(matches!(
        Archive::open_collection_mapped(&p),
        Err(Error::Collection(_))
    ));
}

// ---- The manifest -----------------------------------------------------------------------

const GOOD: &str = r#"{"format": "corfs-collection", "version": 1, "case_insensitive": false,
  "rows": [{"path": "map", "archive": "base-v1.corfs", "size": 812345678901, "root_crc32c": 2882400018},
           {"path": "tiles/14/56/25", "archive": "r/14.corfs", "size": 0, "root_crc32c": 4294967295}]}"#;

#[test]
fn manifests_that_parse() {
    let m = Manifest::parse(GOOD.as_bytes()).unwrap();
    assert!(!m.case_insensitive);
    assert_eq!(m.rows.len(), 2);
    assert_eq!(m.rows[1].path, "tiles/14/56/25");
    assert_eq!(m.rows[1].archive, "r/14.corfs");
    assert_eq!(
        (m.rows[0].size, m.rows[1].root_crc32c),
        (812345678901, u32::MAX)
    );
    // Member order, whitespace and escapes do not matter; no rows is fine; the largest
    // size and the same archive twice with the same pins are fine.
    let m = Manifest::parse(
        "\r\n\t{ \"rows\" : [ {\"root_crc32c\":0,\"size\":9007199254740991,\"archive\":\"a.corfs\",\"path\":\"\\u0074iles\"},\
          {\"path\":\"b\",\"archive\":\"a.corfs\",\"size\":9007199254740991,\"root_crc32c\":0} ] ,\
          \"case_insensitive\" : true , \"version\" : 1 , \"format\" : \"corfs-collection\" } "
            .as_bytes(),
    )
    .unwrap();
    assert!(m.case_insensitive);
    assert_eq!(m.rows[0].path, "tiles");
    assert_eq!(m.rows[0].size, (1 << 53) - 1);
    let empty = r#"{"format":"corfs-collection","version":1,"case_insensitive":false,"rows":[]}"#;
    assert!(Manifest::parse(empty.as_bytes()).unwrap().rows.is_empty());
    // Japanese paths, and a path that shares only a prefix with another row.
    let m = GOOD
        .replace("tiles/14/56/25", "日本/a")
        .replace(r#""path": "map""#, r#""path": "日本/ab""#);
    Manifest::parse(m.as_bytes()).unwrap();
    // Rows that do not overlap: a root row alone; siblings; a name that only begins
    // like another.
    let row = |path: &str, archive: &str| {
        format!(
            r#"{{"path": {}, "archive": "{archive}", "size": 1, "root_crc32c": 2}}"#,
            json_str(path)
        )
    };
    for rows in [
        vec![row("", "a.corfs")],
        vec![row("a/b", "x.corfs"), row("a/c", "x.corfs")],
        vec![
            row("a", "x.corfs"),
            row("ab", "y.corfs"),
            row("a b/c", "y.corfs"),
        ],
        vec![row("tiles/14/5", "x.corfs"), row("tiles/14/56", "y.corfs")],
    ] {
        let text = format!(
            r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [{}]}}"#,
            rows.join(",")
        );
        Manifest::parse(text.as_bytes()).unwrap();
    }
}

/// Every manifest spec/collection.md §11.3 lists as invalid, and more.
#[test]
fn manifests_that_do_not_parse() {
    let row = |path: &str, archive: &str| {
        format!(
            r#"{{"path": {}, "archive": {}, "size": 1, "root_crc32c": 2}}"#,
            json_str(path),
            json_str(archive)
        )
    };
    let with_rows = |ci: bool, rows: &[String]| {
        format!(
            r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": {ci}, "rows": [{}]}}"#,
            rows.join(",")
        )
    };
    let mut bad: Vec<String> = vec![
        GOOD.replace("\"version\": 1", "\"version\": 1.0"),
        GOOD.replace("\"version\": 1", "\"version\": \"1\""),
        GOOD.replace("\"version\": 1,", ""),
        GOOD.replace("812345678901", "-0"),
        GOOD.replace("812345678901", "1e3"),
        GOOD.replace("812345678901", "-1"),
        GOOD.replace("812345678901", "01"),
        GOOD.replace("812345678901", "9007199254740992"),
        GOOD.replace("812345678901", "99999999999999999999999"),
        GOOD.replace("812345678901", "\"1\""),
        GOOD.replace("4294967295", "4294967296"),
        GOOD.replace("\"format\": \"corfs-collection\",", ""),
        GOOD.replace("corfs-collection", "corfs"),
        GOOD.replace("\"case_insensitive\": false", "\"case_insensitive\": 0"),
        GOOD.replace("\"case_insensitive\": false,", ""),
        GOOD.replace("\"rows\"", "\"Rows\""),
        GOOD.replace("\"size\": 0,", "\"size\": 0, \"comment\": \"x\","),
        GOOD.replace(", \"root_crc32c\": 4294967295", ""),
        GOOD.replace("\"size\": 0,", "\"size\": 0, \"size\": 0,"),
        GOOD.replace("{\"format\"", "{\"x\": null, \"format\""),
        format!("\u{feff}{GOOD}"),
        format!("[{GOOD}]"),
        format!("{GOOD} {{}}"),
        GOOD.replace("\"r/14.corfs\"", "\"r/14\\ud800.corfs\""),
        GOOD.replace("\"rows\": [", "\"rows\": {")
            .replace("]}", "}}"),
        GOOD.replace("{\"path\": \"map\",", "[\"path\", \"map\",")
            .replace("2882400018}", "2882400018]"),
        String::new(),
        "{".into(),
        "null".into(),
    ];
    for p in [
        "/tiles", "tiles/", "a//b", "a/../b", "a/./b", ".", "a\u{0}b",
    ] {
        bad.push(with_rows(false, &[row(p, "a.corfs")]));
    }
    let long = "a".repeat(4096);
    for r in [
        "../base.corfs",
        "/data/a.corfs",
        "https://example.com/a.corfs",
        "a\\b.corfs",
        "C:a.corfs",
        "a b.corfs",
        "a%20b.corfs",
        "a?b.corfs",
        "a#b.corfs",
        "日本.corfs",
        "",
        "a/",
        "./a.corfs",
        long.as_str(),
    ] {
        bad.push(with_rows(false, &[row("p", r)]));
    }
    bad.push(with_rows(
        false,
        &[row("a", "x.corfs"), row("a", "y.corfs")],
    ));
    bad.push(with_rows(
        true,
        &[row("Tiles", "x.corfs"), row("tiles", "y.corfs")],
    ));
    bad.push(with_rows(
        true,
        &[row("Tiles/a", "x.corfs"), row("tiles/b", "y.corfs")],
    ));
    bad.push(with_rows(
        true,
        &[row("Tiles", "x.corfs"), row("tiles/b", "y.corfs")],
    ));
    bad.push(with_rows(
        false,
        &[
            row("a", "x.corfs"),
            r#"{"path": "b", "archive": "x.corfs", "size": 2, "root_crc32c": 2}"#.into(),
        ],
    ));
    // Rows that overlap (spec/collection.md §6), in either order, and in a
    // case-insensitive collection.
    for (a, b) in [
        ("", "tiles/14"),
        ("tiles/14", ""),
        ("a", "a/b"),
        ("a/b", "a"),
        ("a", "a/b/c/d"),
    ] {
        for ci in [false, true] {
            bad.push(with_rows(ci, &[row(a, "x.corfs"), row(b, "y.corfs")]));
        }
    }
    bad.push(with_rows(
        false,
        &[row("x", "x.corfs"), row("", "x.corfs"), row("y", "x.corfs")],
    ));
    bad.push(with_rows(true, &[row("", "x.corfs"), row("", "x.corfs")]));
    // Ignoring case, upper case in a row path (spec/collection.md §6).
    bad.push(with_rows(true, &[row("Tiles", "x.corfs")]));
    bad.push(with_rows(true, &[row("tiles/A", "x.corfs")]));
    for (i, text) in bad.iter().enumerate() {
        match Manifest::parse(text.as_bytes()) {
            Err(Error::Collection(_)) => {}
            r => panic!("#{i} {text:?}: {r:?}"),
        }
    }
    // Ignoring case, lower case and letters other than ASCII A-Z are allowed in paths;
    // the archive reference is not a path of the tree and is not folded.
    Manifest::parse(
        with_rows(
            true,
            &[row("tiles", "X.corfs"), row("Ｔｉｌｅｓ/É", "y.corfs")],
        )
        .as_bytes(),
    )
    .unwrap();
    // Case-sensitive: `Tiles` and `tiles` are different rows.
    Manifest::parse(
        with_rows(false, &[row("Tiles", "x.corfs"), row("tiles/b", "y.corfs")]).as_bytes(),
    )
    .unwrap();
    // Another version: told apart from an invalid manifest, even with members a
    // version 1 manifest would not have.
    for v in ["2", "0", "99999999999"] {
        let text = GOOD.replace(
            "\"version\": 1",
            &format!("\"version\": {v}, \"new\": {{\"x\": [1]}}"),
        );
        match Manifest::parse(text.as_bytes()) {
            Err(Error::Corrupt {
                cause: FormatError::UnsupportedVersion(_),
                ..
            }) => {}
            r => panic!("version {v}: {r:?}"),
        }
    }
}

#[test]
fn spec_examples_parse() {
    let spec =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/collection.md"))
            .unwrap();
    // A Windows checkout may have CRLF line ends.
    let spec = spec.replace("\r\n", "\n");
    let mut n = 0;
    for block in spec.split("```json\n").skip(1) {
        let block = block.split("```").next().unwrap();
        // The fragment of re-pointed rows is not a whole manifest.
        if block.trim_start().starts_with('{') && block.contains("\"format\"") {
            let m = Manifest::parse(block.as_bytes()).unwrap();
            // The examples are written in the canonical form that `to_json` writes.
            assert_eq!(m.to_json(), block);
            n += 1;
        }
    }
    assert_eq!(n, 3);
    assert_eq!(
        resolve_url(
            "https://example.com/maps/world.corfs.json?sv=1&sig=x",
            "r/14.corfs"
        ),
        "https://example.com/maps/r/14.corfs?sv=1&sig=x"
    );
}

/// `to_json` writes what `parse` reads back, rows in the canonical order whatever
/// their order before, names escaped only as JSON requires.
#[test]
fn to_json_round_trips_in_canonical_order() {
    let row = |path: &str, archive: &str, size, crc| corfs::collection::Row {
        path: path.into(),
        archive: archive.into(),
        size,
        root_crc32c: crc,
    };
    let rows = vec![
        row("tiles/b", "b.corfs", 9_007_199_254_740_991, u32::MAX),
        row("base", "base.corfs", 0, 0),
        row("q\"\\\t\u{1}é/日本", "sub/x~y_z-1.corfs", 7, 1),
        row("tiles/a", "b.corfs", 9_007_199_254_740_991, u32::MAX),
    ];
    let m = Manifest {
        case_insensitive: true,
        rows: rows.clone(),
    };
    let text = m.to_json();
    assert!(text.contains(r#""q\"\\\u0009\u0001é/日本""#), "{text}");
    let back = Manifest::parse(text.as_bytes()).unwrap();
    let mut sorted = rows.clone();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(back.rows, sorted);
    assert!(back.case_insensitive);
    let mut reversed = m.clone();
    reversed.rows.reverse();
    assert_eq!(reversed.to_json(), text);
    // No rows.
    let empty = Manifest {
        case_insensitive: false,
        rows: vec![],
    };
    assert_eq!(
        empty.to_json(),
        "{\n  \"format\": \"corfs-collection\",\n  \"version\": 1,\n  \"case_insensitive\": false,\n  \"rows\": []\n}\n"
    );
    Manifest::parse(empty.to_json().as_bytes()).unwrap();
}

// ---- Requests, caching and threads -----------------------------------------------------

/// Tiles of about 3 KB: `tiles/14/{region}/25/{x}/{y}.png`, 16 x 16 per region.
fn tiles(regions: &[&str], seed: u8) -> Tree {
    let mut t = Tree::new();
    for r in regions {
        for x in 0..16 {
            for y in 0..16 {
                let p = format!("tiles/14/{r}/25/{x}/{y}.png");
                let len = 2000 + (x * 16 + y) * 8;
                let data = (0..len).map(|i| (i as u8) ^ seed ^ (x as u8)).collect();
                with_parents(&mut t, &p);
                t.insert(p, Some(data));
            }
        }
    }
    t
}

/// Requests and bytes of each step of reading a remote collection (no time is
/// measured). The numbers are recorded in docs/roadmap.md.
#[test]
fn requests_of_a_remote_collection() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    // Two regions merged into one archive that two rows name, and a region of its own.
    let merged = pack_tree(
        d,
        "r-55-57.corfs",
        &tiles(&["55", "57"], 1),
        false,
        64 << 10,
    );
    let region = pack_tree(d, "r-56-v2.corfs", &tiles(&["56"], 2), false, 64 << 10);
    let m = write_manifest(
        d,
        "m.corfs.json",
        &manifest(
            false,
            &[
                ("tiles/14/55/25", &merged),
                ("tiles/14/56/25", &region),
                ("tiles/14/57/25", &merged),
            ],
        ),
    );
    let (a, c) = open_remote(d, &m, RemoteOptions::for_collection());
    let mut rows = Vec::new();
    let mut step = |what: &str, r: (u64, u64)| {
        println!("{what}: {} requests, {} bytes", r.0, r.1);
        rows.push(r);
    };
    step("open (manifest given)", c.take());
    a.get("tiles/14/56/25/3/4.png").unwrap().unwrap();
    step("first tile of an archive", c.take());
    a.get("tiles/14/56/25/3/5.png").unwrap().unwrap();
    step("second tile, same archive", c.take());
    a.get("tiles/14/55/25/3/4.png").unwrap().unwrap();
    step("first tile of the merged archive (two regions)", c.take());
    a.read_dir("tiles/14").unwrap();
    step("list an ancestor of the rows", c.take());
    a.read_dir("tiles/14/56/25/3").unwrap();
    step("list a directory of the region (open)", c.take());
    assert_eq!(a.stat("tiles/14/56").unwrap(), Some(Stat::Dir));
    step("stat a directory rows make", c.take());
    let region_size = region.size;
    // The first tile: open (a 16 KiB prefix holds header and root), one block, the tile.
    assert_eq!(rows[0], (0, 0));
    assert_eq!(rows[1].0, 3);
    assert_eq!(rows[2].0, 1, "the block is cached");
    assert_eq!(rows[3].0, 3);
    assert_eq!(rows[4], (0, 0), "the rows answer");
    assert_eq!(rows[6], (0, 0));
    assert!(
        rows[1].1 < (16 << 10) + 2 * (64 << 10) + 4096,
        "{rows:?} {region_size}"
    );

    // Listings with no archive open yet: above the rows, none is read; a region's
    // directory opens its archive (one 16 KiB prefix holds header and root) and reads
    // the index block of the directory.
    let (a, c) = open_remote(d, &m, RemoteOptions::for_collection());
    assert_eq!(a.read_dir("").unwrap().len(), 1);
    assert_eq!(a.read_dir("tiles/14").unwrap().len(), 3);
    let ancestors = c.take();
    println!(
        "list ancestors of the rows, nothing open: {} requests, {} bytes",
        ancestors.0, ancestors.1
    );
    assert_eq!(ancestors, (0, 0));
    assert_eq!(a.read_dir("tiles/14/56/25").unwrap().len(), 16);
    let region_dir = c.take();
    println!(
        "list a region's directory, region not open: {} requests, {} bytes",
        region_dir.0, region_dir.1
    );
    assert_eq!(region_dir.0, 2);

    // A path no row covers costs nothing.
    let m2 = write_manifest(
        d,
        "regions.corfs.json",
        &manifest(false, &[("tiles/14/56/25", &region)]),
    );
    let (a, c) = open_remote(d, &m2, RemoteOptions::for_collection());
    assert_eq!(a.get("tiles/14/57/25/3/4.png").unwrap(), None);
    assert_eq!(a.read_dir("tiles/14").unwrap().len(), 1);
    let none = c.take();
    println!(
        "tile under no row, and listing its parent: {} requests, {} bytes",
        none.0, none.1
    );
    assert_eq!(none, (0, 0));

    // The default 64 KiB prefix would fetch four times the bytes to open the region.
    let (a, c) = open_remote(d, &m2, RemoteOptions::default());
    a.get("tiles/14/56/25/3/4.png").unwrap().unwrap();
    let wide = c.take();
    println!(
        "first tile with a 64 KiB prefix: {} requests, {} bytes",
        wide.0, wide.1
    );
    assert_eq!(wide.0, 3);
    assert!(wide.1 > rows[1].1 + (40 << 10), "{wide:?} vs {:?}", rows[1]);
}

/// A part smaller than the collection's 16 KiB prefix arrives whole when it is opened:
/// its first tile costs that one request (it was three: prefix, index block, tile),
/// and its other tiles and listings none.
#[test]
fn a_small_part_is_read_with_its_open() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let mut t = Tree::new();
    for x in 0..4 {
        for y in 0..4 {
            let p = format!("tiles/14/58/25/{x}/{y}.png");
            with_parents(&mut t, &p);
            t.insert(p, Some(vec![x * 4 + y; 300]));
        }
    }
    let small = pack_tree(d, "r-58.corfs", &t, false, 64 << 10);
    assert!(small.size < 16 << 10, "{}", small.size);
    let m = write_manifest(
        d,
        "m.corfs.json",
        &manifest(false, &[("tiles/14/58/25", &small)]),
    );
    let (a, c) = open_remote(d, &m, RemoteOptions::for_collection());
    assert_eq!(c.take(), (0, 0));
    a.get("tiles/14/58/25/1/2.png").unwrap().unwrap();
    let first = c.take();
    println!(
        "first tile of a small part: {} requests, {} bytes",
        first.0, first.1
    );
    assert_eq!(first, (1, small.size));
    assert_eq!(
        a.get("tiles/14/58/25/3/3.png").unwrap().unwrap()[..],
        [15; 300]
    );
    assert_eq!(a.read_dir("tiles/14/58/25/2").unwrap().len(), 4);
    assert_eq!(c.take(), (0, 0));
}

/// One block cache for all archives: with room for one block, reading archives in
/// turn refetches; with room for both, it does not.
#[test]
fn archives_share_the_block_cache_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let a1 = pack_tree(d, "a.corfs", &tiles(&["1"], 3), false, 64 << 10);
    let a2 = pack_tree(d, "b.corfs", &tiles(&["2"], 4), false, 64 << 10);
    let m = write_manifest(
        d,
        "m.corfs.json",
        &manifest(false, &[("tiles/14/1", &a1), ("tiles/14/2", &a2)]),
    );
    let block = |name: &str| {
        let bytes = fs::read(d.join(name)).unwrap();
        common::blocks(&bytes)
            .iter()
            .map(|(_, e)| e.length as usize)
            .max()
            .unwrap()
    };
    let one = block("a.corfs").max(block("b.corfs"));
    let run = |cap: usize| {
        let opts = RemoteOptions {
            block_cache_bytes: cap,
            ..RemoteOptions::for_collection()
        };
        let (a, c) = open_remote(d, &m, opts);
        for p in ["tiles/14/1/25/0/0.png", "tiles/14/2/25/0/0.png"] {
            a.get(p).unwrap().unwrap();
        }
        c.take();
        // Same blocks again: only the files' bodies, unless a block was evicted.
        for p in ["tiles/14/1/25/0/1.png", "tiles/14/2/25/0/1.png"] {
            a.get(p).unwrap().unwrap();
        }
        c.take().0
    };
    assert_eq!(run(2 * one + 1024), 2, "both blocks fit the shared budget");
    assert_eq!(
        run(one),
        4,
        "one budget for both archives: each evicts the other"
    );
}

/// Threads that use an archive for the first time together open it once.
#[test]
fn first_use_from_many_threads_opens_once() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let r = pack_tree(d, "r.corfs", &tiles(&["1"], 5), false, 64 << 10);
    let m = write_manifest(d, "m.corfs.json", &manifest(false, &[("tiles", &r)]));
    let text = fs::read(&m).unwrap();
    let opened = Arc::new(AtomicU64::new(0));
    let (dir, o) = (d.to_owned(), opened.clone());
    let a = Archive::open_collection_remote(
        &text,
        move |r| {
            o.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            Ok(Src::new(fs::read(dir.join(r))?))
        },
        RemoteOptions::for_collection(),
    )
    .unwrap();
    let barrier = Barrier::new(8);
    std::thread::scope(|s| {
        for i in 0..8 {
            let (a, barrier) = (&a, &barrier);
            s.spawn(move || {
                barrier.wait();
                let p = format!("tiles/14/1/25/{i}/{i}.png");
                assert!(a.get(&p).unwrap().is_some());
            });
        }
    });
    assert_eq!(opened.load(Ordering::SeqCst), 1);
}

/// What each step of a lookup reads, per archive: the rows pick one archive only.
#[test]
fn a_lookup_reads_one_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    // `other.corfs` also holds region 2, outside its row (invalid, spec §6): it is
    // never asked for it.
    let other = pack_tree(d, "other.corfs", &tiles(&["1", "2"], 6), false, 64 << 10);
    let r = pack_tree(d, "r.corfs", &tiles(&["2"], 7), false, 64 << 10);
    let m = write_manifest(
        d,
        "m.corfs.json",
        &manifest(false, &[("tiles/14/1", &other), ("tiles/14/2", &r)]),
    );
    let text = fs::read(&m).unwrap();
    let log: Arc<std::sync::Mutex<BTreeMap<String, u64>>> = Arc::default();
    let (dir, l) = (d.to_owned(), log.clone());
    let a = Archive::open_collection_remote(
        &text,
        move |r| {
            *l.lock().unwrap().entry(r.to_owned()).or_default() += 1;
            Ok(Src::new(fs::read(dir.join(r))?))
        },
        RemoteOptions::for_collection(),
    )
    .unwrap();
    // Missing in the region's archive: the other one (which has it) is not asked.
    assert_eq!(a.get("tiles/14/2/25/99/0.png").unwrap(), None);
    assert!(a.get("tiles/14/2/25/1/0.png").unwrap().is_some());
    assert_eq!(a.read_dir("tiles/14/2/25").unwrap().len(), 16);
    assert_eq!(log.lock().unwrap().keys().collect::<Vec<_>>(), ["r.corfs"]);
}

// ---- Over HTTP --------------------------------------------------------------------------

#[cfg(feature = "http")]
mod http {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// Serves the files of a directory with `Range` requests, and logs each request
    /// target (path and query).
    fn serve(root: PathBuf) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, l) = (root.clone(), l.clone());
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    r.read_line(&mut first).unwrap();
                    let target = first.split(' ').nth(1).unwrap_or("/").to_owned();
                    let mut range = None;
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                            range = Some(v.trim().to_owned());
                        }
                    }
                    l.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap().trim_start_matches('/');
                    let mut out = stream;
                    let Ok(data) = fs::read(root.join(path)) else {
                        let _ = out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    };
                    // A plain GET (the manifest's) is answered whole, as any server does.
                    let (head, body) = match range {
                        Some(range) => {
                            let (a, b) = range
                                .strip_prefix("bytes=")
                                .unwrap()
                                .split_once('-')
                                .unwrap();
                            let a: usize = a.parse().unwrap();
                            let b: usize = b.parse::<usize>().unwrap().min(data.len() - 1);
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                data.len(),
                                b - a + 1
                            );
                            (head, &data[a..=b])
                        }
                        None => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                data.len()
                            ),
                            &data[..],
                        ),
                    };
                    let _ = out.write_all(head.as_bytes());
                    let _ = out.write_all(body);
                });
            }
        });
        (format!("http://{addr}"), log)
    }

    #[test]
    fn a_collection_by_url_keeps_the_query() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("maps");
        fs::create_dir_all(&d).unwrap();
        let m = boundary_collection(&d, false);
        let (host, log) = serve(tmp.path().to_owned());
        let url = format!("{host}/maps/m.corfs.json?tok=a%2Fb#frag");
        let a = Archive::open_collection_url(&url).unwrap();
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["/maps/m.corfs.json?tok=a%2Fb"]
        );
        let local = open(&m, Mode::Mapped);
        let t = |p: &str| a.get(p).unwrap().map(|c| c.into_owned());
        assert_eq!(
            t("tiles/14/56/a.png"),
            local
                .get("tiles/14/56/a.png")
                .unwrap()
                .map(|c| c.into_owned())
        );
        assert_eq!(names(&a, ""), names(&local, ""));
        let targets = log.lock().unwrap().clone();
        assert!(
            targets.iter().skip(1).all(|t| t.ends_with("?tok=a%2Fb")),
            "{targets:?}"
        );
        assert!(
            targets
                .iter()
                .any(|t| t.starts_with("/maps/v2/tiles-14.corfs?"))
        );
        assert!(Archive::open_collection_url(&format!("{host}/maps/none.json")).is_err());
    }
}

// ---- Archives kept open (LRU) ------------------------------------------------------------

/// Counts the sources (one per open remote archive) alive and ever made.
#[derive(Clone, Default)]
struct Live {
    alive: Arc<AtomicU64>,
    opened: Arc<AtomicU64>,
}

struct Tracked(Counted, Live);

impl Drop for Tracked {
    fn drop(&mut self) {
        self.1.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

impl RangeSource for Tracked {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.0.read_range(offset, len)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.0.read_prefix(max_len)
    }
}

/// A remote collection whose open archives are counted.
fn open_tracked(dir: &Path, manifest: &Path, opts: RemoteOptions) -> (Archive, Counter, Live) {
    let text = fs::read(manifest).unwrap();
    let (c, live) = (Counter::default(), Live::default());
    let (d, c2, l2) = (dir.to_owned(), c.clone(), live.clone());
    let a = Archive::open_collection_remote(
        &text,
        move |r| {
            l2.alive.fetch_add(1, Ordering::SeqCst);
            l2.opened.fetch_add(1, Ordering::SeqCst);
            let src = Counted(Src::new(fs::read(d.join(r))?), c2.clone());
            Ok(Tracked(src, l2.clone()))
        },
        opts,
    )
    .unwrap();
    (a, c, live)
}

/// Five regions, each its own archive and row: `tiles/14/{1..=5}`.
fn regions(d: &Path) -> PathBuf {
    let packed: Vec<(String, Packed)> = (1..=5)
        .map(|i| {
            let r = i.to_string();
            let p = pack_tree(
                d,
                &format!("r{i}.corfs"),
                &tiles(&[&r], i as u8),
                false,
                64 << 10,
            );
            (format!("tiles/14/{i}"), p)
        })
        .collect();
    let rows: Vec<(&str, &Packed)> = packed.iter().map(|(p, a)| (p.as_str(), a)).collect();
    write_manifest(d, "m.corfs.json", &manifest(false, &rows))
}

fn tile(i: usize, x: usize) -> String {
    format!("tiles/14/{i}/25/{x}/0.png")
}

/// Never more archives open than the limit; a closed archive is opened again when used,
/// and its index blocks come from the shared cache when they are still there.
#[test]
fn open_archives_stay_within_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let m = regions(d);
    let opts = RemoteOptions {
        max_open_archives: 2,
        ..RemoteOptions::for_collection()
    };
    let (a, c, live) = open_tracked(d, &m, opts);
    for round in 0..3 {
        for i in 1..=5 {
            assert!(a.get(&tile(i, round)).unwrap().is_some());
            assert!(
                live.alive.load(Ordering::SeqCst) <= 2,
                "round {round} archive {i}"
            );
        }
    }
    // Every use of a closed archive opens it again: 5 per round.
    assert_eq!(live.opened.load(Ordering::SeqCst), 15);
    assert_eq!(live.alive.load(Ordering::SeqCst), 2);
    // The most recently used stay open: no request to use them again.
    c.take();
    a.get(&tile(5, 0)).unwrap().unwrap();
    a.get(&tile(4, 0)).unwrap().unwrap();
    assert_eq!(c.take().0, 2, "only the two tiles");

    // Using a closed archive again: its header and root again (one 16 KiB request), its
    // block from the cache, the tile.
    a.get(&tile(1, 4)).unwrap().unwrap();
    let cached = c.take();
    println!(
        "a closed archive used again, block cached: {} requests, {} bytes",
        cached.0, cached.1
    );
    assert_eq!(cached.0, 2);
    // With a cache too small to keep the block: one request more.
    let opts = RemoteOptions {
        block_cache_bytes: 1,
        max_open_archives: 1,
        ..RemoteOptions::for_collection()
    };
    let (a, c, _) = open_tracked(d, &m, opts);
    a.get(&tile(1, 0)).unwrap().unwrap();
    a.get(&tile(2, 0)).unwrap().unwrap();
    c.take();
    a.get(&tile(1, 1)).unwrap().unwrap();
    let uncached = c.take();
    println!(
        "a closed archive used again, block not cached: {} requests, {} bytes",
        uncached.0, uncached.1
    );
    assert_eq!(uncached.0, 3);
}

/// The two ways a collection keeps archives, at their boundary: with no more archives
/// than the limit each is opened once and kept, and `get` lends mapped bytes; with one
/// more, never more than the limit are kept and `get` copies, while `File::as_bytes`
/// still lends. What is read is the same.
#[test]
fn kept_or_closed_at_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let m = regions(d);
    let all: Vec<String> = (1..=5)
        .flat_map(|i| (0..3).map(move |x| tile(i, x)))
        .collect();
    let mut seen = None;
    for max in [5, 4] {
        let opts = RemoteOptions {
            max_open_archives: max,
            ..RemoteOptions::for_collection()
        };
        let (a, _, live) = open_tracked(d, &m, opts);
        for round in 0..3 {
            for p in &all {
                assert!(a.get(p).unwrap().is_some());
                assert!(
                    live.alive.load(Ordering::SeqCst) <= max as u64,
                    "{max} {round}"
                );
            }
        }
        let opened = live.opened.load(Ordering::SeqCst);
        if max == 5 {
            assert_eq!(opened, 5, "each archive opened once");
            assert_eq!(live.alive.load(Ordering::SeqCst), 5);
        } else {
            assert!(opened > 5, "{opened}");
        }

        let mapped = Archive::open_collection_mapped_with(&m, max).unwrap();
        assert!(mapped.is_mapped());
        assert_eq!(mapped.get_borrows(), max == 5);
        let got: Vec<Vec<u8>> = all
            .iter()
            .map(|p| {
                let d = mapped.get(p).unwrap().unwrap();
                assert_eq!(matches!(d, std::borrow::Cow::Borrowed(_)), max == 5, "{p}");
                d.into_owned()
            })
            .collect();
        let many = mapped.get_many(&[&all[0], &all[14]]).unwrap();
        for d in &many {
            let d = d.as_ref().unwrap();
            assert_eq!(matches!(d, std::borrow::Cow::Borrowed(_)), max == 5);
        }
        let f = mapped.open_file(&all[0]).unwrap().unwrap();
        assert_eq!(f.as_bytes(), Some(got[0].as_slice()));
        match &seen {
            None => seen = Some(got),
            Some(s) => assert_eq!(s, &got, "the same bytes either way"),
        }
    }
    // A single archive: `get` lends when mapped.
    assert!(
        Archive::open_mapped(&d.join("r1.corfs"))
            .unwrap()
            .get_borrows()
    );
    assert!(
        !Archive::open_unmapped(&d.join("r1.corfs"))
            .unwrap()
            .get_borrows()
    );
}

/// An archive replaced while closed is checked against its row when opened again.
#[test]
fn reopening_checks_the_row_again() {
    for mode in MODES {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let m = regions(d);
        let a = open_max(&m, mode, 1);
        a.get(&tile(1, 0)).unwrap().unwrap();
        a.get(&tile(2, 0)).unwrap().unwrap();
        // Archive 1 is closed now: replace it with another version.
        let other = pack_tree(d, "other.corfs", &tiles(&["1"], 99), false, 64 << 10);
        fs::rename(d.join(&other.name), d.join("r1.corfs")).unwrap();
        let e = a.get(&tile(1, 0)).unwrap_err();
        assert!(
            collection_error(e).contains("does not match its row"),
            "{mode:?}"
        );
        // The archive in use is unaffected.
        assert!(a.get(&tile(2, 1)).unwrap().is_some());
    }
}

/// A `File` keeps its archive open after the collection closed it: reads and the
/// mapped bytes stay valid.
#[test]
fn files_outlive_their_archive_in_the_collection() {
    for mode in MODES {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let m = regions(d);
        let a = open_max(&m, mode, 1);
        let want = a.get(&tile(1, 3)).unwrap().unwrap().into_owned();
        let mut f = a.open_file(&tile(1, 3)).unwrap().unwrap();
        let bytes = f.as_bytes().map(|b| b.as_ptr());
        for i in 2..=5 {
            a.get(&tile(i, 0)).unwrap().unwrap();
        }
        // Archive 1 is no longer among the collection's open archives.
        if mode == Mode::Mapped {
            let b = f.as_bytes().unwrap();
            assert_eq!(Some(b.as_ptr()), bytes);
            assert_eq!(b, want.as_slice());
        } else {
            assert!(f.as_bytes().is_none());
        }
        let mut got = Vec::new();
        f.read_to_end(&mut got).unwrap();
        assert_eq!(got, want, "{mode:?}");
        // The collection opens it again for itself.
        assert_eq!(
            a.get(&tile(1, 3)).unwrap().unwrap().as_ref(),
            want.as_slice()
        );
    }
}

/// Threads using more archives than are kept open, at random: every read is right, no
/// deadlock, and never more archives kept than the limit (plus those in use).
#[test]
fn many_threads_over_more_archives_than_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let m = regions(d);
    let want: BTreeMap<String, Vec<u8>> = {
        let a = open(&m, Mode::Mapped);
        (1..=5)
            .flat_map(|i| (0..16).map(move |x| tile(i, x)))
            .map(|p| {
                let v = a.get(&p).unwrap().unwrap().into_owned();
                (p, v)
            })
            .collect()
    };
    let want = Arc::new(want);
    for mode in MODES {
        let threads = 8;
        let (a, live) = match mode {
            Mode::Remote => {
                let opts = RemoteOptions {
                    max_open_archives: 2,
                    ..RemoteOptions::for_collection()
                };
                let (a, _, live) = open_tracked(d, &m, opts);
                (a, Some(live))
            }
            mode => (open_max(&m, mode, 2), None),
        };
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let (a, want, barrier, live) =
                    (a.clone(), want.clone(), barrier.clone(), live.clone());
                std::thread::spawn(move || {
                    let mut rng = Rng::new(t as u64 + 1);
                    barrier.wait();
                    for _ in 0..300 {
                        let p = tile(1 + rng.below(5), rng.below(16));
                        match rng.below(3) {
                            0 => assert_eq!(a.get(&p).unwrap().as_deref(), Some(&want[&p][..])),
                            1 => {
                                let got = a.get_many(&[&p, &tile(1 + rng.below(5), 0)]).unwrap();
                                assert_eq!(got[0].as_deref(), Some(&want[&p][..]));
                            }
                            _ => {
                                let mut f = a.open_file(&p).unwrap().unwrap();
                                let mut got = Vec::new();
                                f.read_to_end(&mut got).unwrap();
                                assert_eq!(got, want[&p]);
                            }
                        }
                        if let Some(l) = &live {
                            // Kept: at most 2; in use: at most one per thread (each holds
                            // one archive at a time, or two in `get_many`).
                            assert!(l.alive.load(Ordering::SeqCst) <= 2 + 2 * threads as u64);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        if let Some(l) = &live {
            assert!(l.alive.load(Ordering::SeqCst) <= 2, "{mode:?}");
        }
    }
}
