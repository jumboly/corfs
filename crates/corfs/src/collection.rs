//! CORFS collections: several archives read as one (`spec/collection.md`).
//!
//! A collection is opened from its manifest with one of
//! [`Archive::open_collection_mapped`](crate::Archive::open_collection_mapped),
//! [`open_collection_unmapped`](crate::Archive::open_collection_unmapped),
//! [`open_collection_remote`](crate::Archive::open_collection_remote) or (feature
//! `http`) `open_collection_url`, and is then read through the same [`Archive`]
//! methods as a single archive. This module holds the manifest ([`Manifest`]) and the
//! backend that routes each lookup to the one archive that answers it.

mod json;

use crate::index::Stat;
use crate::index::searched;
use crate::remote::{BlockCache, FileSource, RangeSource, RemoteOptions};
use crate::{Archive, DirEntry, Error, FormatError, Result};
use corfs_core::{Kind, validate_path};
use json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

/// How many archives a collection keeps open by default
/// ([`RemoteOptions::max_open_archives`]).
///
/// Each open archive holds a file descriptor (positioned reads), a memory mapping
/// (mapped) or its header and root table in memory (remote), so an unbounded number
/// would exhaust the process's limits with a large collection. 128 stays at half of the
/// smallest default descriptor limit among common systems (macOS: 256 per process;
/// Linux: 1024; Windows has no such small limit), leaving the other half to the rest of
/// the process, and far below the default mapping limit (Linux: 65530 per process).
pub const DEFAULT_MAX_OPEN_ARCHIVES: usize = 128;

/// Largest manifest accepted (spec/collection.md §2).
pub const MAX_MANIFEST_LEN: u64 = 16 << 20;

/// Largest `size` a row may give: integers a JSON reader using doubles keeps exact.
const MAX_SIZE: u64 = (1 << 53) - 1;

/// Longest archive reference (spec/collection.md §4).
const MAX_REFERENCE_LEN: usize = 4095;

/// A parsed and validated collection manifest (spec/collection.md §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub case_insensitive: bool,
    /// In the order of the manifest, which has no meaning.
    pub rows: Vec<Row>,
}

/// One row: everything at or below `path` is read from `archive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// `""` (the root) or a valid archive path.
    pub path: String,
    /// The archive's location relative to the manifest's (spec/collection.md §4).
    pub archive: String,
    /// The archive's `archive_length`.
    pub size: u64,
    /// The CRC-32C of the archive's root table, as its header holds it.
    pub root_crc32c: u32,
}

fn invalid(what: impl std::fmt::Display) -> Error {
    Error::Collection(format!("invalid collection manifest: {what}"))
}

impl Manifest {
    /// Parses `text` and checks the rules of spec/collection.md §3, §4 and §6 that the
    /// manifest alone decides: all but the archives' extent, which
    /// [`out_of_place`](Self::out_of_place) checks against an archive. Fails with
    /// [`Error::Collection`], or for a manifest of another version with
    /// [`Error::Corrupt`] whose cause is [`FormatError::UnsupportedVersion`].
    pub fn parse(text: &[u8]) -> Result<Manifest> {
        if text.len() as u64 > MAX_MANIFEST_LEN {
            return Err(invalid("larger than 16 MiB"));
        }
        let top = json::parse(text).map_err(|e| invalid(format!("byte {}: {}", e.at, e.what)))?;
        let Value::Obj(members) = top else {
            return Err(invalid("the top-level value is not an object"));
        };
        let member = |name: &str| members.iter().find(|(n, _)| n == name).map(|(_, v)| v);
        // The format mark and the version come first, so that a manifest of a later
        // version is reported as such rather than by whatever else it changed.
        match member("format") {
            Some(Value::Str(f)) if f == "corfs-collection" => {}
            _ => return Err(invalid("\"format\" is not \"corfs-collection\"")),
        }
        let version = member("version").and_then(integer_text);
        match version {
            Some("1") => {}
            Some(v) => {
                return Err(Error::Corrupt {
                    at: "collection manifest".into(),
                    cause: FormatError::UnsupportedVersion(v.parse().unwrap_or(u32::MAX)),
                });
            }
            None => return Err(invalid("\"version\" is not an integer")),
        }
        exact_members(
            &members,
            &["format", "version", "case_insensitive", "rows"],
            "",
        )?;
        let Some(Value::Bool(case_insensitive)) = member("case_insensitive") else {
            return Err(invalid("\"case_insensitive\" is not true or false"));
        };
        let Some(Value::Arr(items)) = member("rows") else {
            return Err(invalid("\"rows\" is not an array"));
        };
        let mut rows = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            rows.push(row(i, item)?);
        }
        let m = Manifest {
            case_insensitive: *case_insensitive,
            rows,
        };
        Layout::new(&m)?;
        Ok(m)
    }

    /// The manifest as JSON text in the canonical order (spec/collection.md §6: rows
    /// by the bytes of `path`, ascending), one row per line and a final line break,
    /// so that the same rows in any order give the same bytes. Does not check the
    /// rules: [`parse`](Self::parse) the text to do that.
    pub fn to_json(&self) -> String {
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        // Stable, and ties (only in an invalid manifest) keep their order: the output
        // still depends on the rows alone.
        rows.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        let mut s = String::from("{\n  \"format\": \"corfs-collection\",\n  \"version\": 1,\n");
        s.push_str(&format!(
            "  \"case_insensitive\": {},\n  \"rows\": [",
            self.case_insensitive
        ));
        for (i, r) in rows.iter().enumerate() {
            s.push_str(if i == 0 { "\n    " } else { ",\n    " });
            s.push_str("{\"path\": ");
            json_string(&mut s, &r.path);
            s.push_str(", \"archive\": ");
            json_string(&mut s, &r.archive);
            s.push_str(&format!(
                ", \"size\": {}, \"root_crc32c\": {}}}",
                r.size, r.root_crc32c
            ));
        }
        s.push_str(if rows.is_empty() {
            "]\n}\n"
        } else {
            "\n  ]\n}\n"
        });
        s
    }
}

impl Manifest {
    /// The entries of one archive of this manifest that lie outside its rows
    /// (spec/collection.md §6, the archive's extent): `archive`, opened from
    /// `reference` (and already checked against its row, §5), may hold only what is
    /// at or below the rows that name it, and directory entries at the ancestors of
    /// those rows' paths. Anything else is never read by the rules of §7, and would
    /// show once the archive is merged with others or named by another row.
    ///
    /// Returns at most `limit` paths (at least one, if there is any), each the topmost
    /// offending entry of its subtree, so that a report can stop early in an archive
    /// whose directories above the rows hold many entries.
    ///
    /// Only the listings of the directories above the archive's rows are read, never
    /// anything below a row: in an archive without such entries those listings hold
    /// the rows' ancestors alone, so the cost follows the rows, not the archive's size.
    /// This belongs to making and checking a collection (`collection create` /
    /// `check`), not to reading one: a reader assumes there are none.
    pub fn out_of_place(
        &self,
        reference: &str,
        archive: &Archive,
        limit: usize,
    ) -> Result<Vec<String>> {
        // Also checks the rules between rows, which the walk below relies on: with
        // overlapping rows, a row's ancestor could also be a row.
        Layout::new(self)?;
        // Paths as stored compare as they are: a case-insensitive archive and its rows
        // are both in lower case (spec/collection.md §6).
        let mine: HashSet<&[u8]> = self
            .rows
            .iter()
            .filter(|r| r.archive == reference)
            .map(|r| r.path.as_bytes())
            .collect();
        if mine.is_empty() {
            return Err(invalid(format!(
                "archive {reference:?} is not named by the manifest"
            )));
        }
        // The rows' proper ancestors (`T` in spec §6).
        let mut above: HashSet<&[u8]> = HashSet::new();
        for p in &mine {
            if p.is_empty() {
                continue;
            }
            above.insert(b"");
            let mut end = 0;
            while let Some(slash) = p.get(end..).and_then(|r| r.iter().position(|&b| b == b'/')) {
                end += slash;
                above.insert(p.get(..end).unwrap_or_default());
                end += 1;
            }
        }
        let limit = limit.max(1);
        let mut out = Vec::new();
        // The directories still to list; a stack, so that depth costs no call stack.
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            // Everything below a row of this archive belongs to it: not read.
            if mine.contains(dir.as_bytes()) {
                continue;
            }
            let flow = archive.list(&dir, None, None, |name, st| {
                let path = if dir.is_empty() {
                    name.to_owned()
                } else {
                    format!("{dir}/{name}")
                };
                let k = path.as_bytes();
                if st == Stat::Dir && (mine.contains(k) || above.contains(k)) {
                    stack.push(path);
                    return ControlFlow::Continue(());
                }
                out.push(path);
                if out.len() >= limit {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })?;
            if flow.is_break() {
                break;
            }
        }
        Ok(out)
    }
}

/// Appends `v` as a JSON string. Only what JSON requires is escaped (`"`, `\` and the
/// control characters), so names stay readable, UTF-8 included.
fn json_string(s: &mut String, v: &str) {
    s.push('"');
    for c in v.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            c if u32::from(c) < 0x20 => s.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => s.push(c),
        }
    }
    s.push('"');
}

/// The text of an integer as spec/collection.md §3 allows it: `0|[1-9][0-9]*`.
fn integer_text(v: &Value) -> Option<&str> {
    let Value::Num(t) = v else { return None };
    let digits = t.bytes().all(|b| b.is_ascii_digit());
    (digits && !t.is_empty() && (t == "0" || !t.starts_with('0'))).then_some(t.as_str())
}

fn integer(v: &Value, max: u64) -> Option<u64> {
    integer_text(v)?.parse::<u64>().ok().filter(|&n| n <= max)
}

/// Exactly the members `names` (the parser has already refused duplicates).
fn exact_members(members: &[(String, Value)], names: &[&str], at: &str) -> Result<()> {
    if let Some((n, _)) = members.iter().find(|(n, _)| !names.contains(&n.as_str())) {
        return Err(invalid(format!("{at}unknown member {n:?}")));
    }
    if let Some(n) = names.iter().find(|n| !members.iter().any(|(m, _)| m == *n)) {
        return Err(invalid(format!("{at}missing member \"{n}\"")));
    }
    Ok(())
}

fn row(i: usize, v: &Value) -> Result<Row> {
    let at = format!("rows[{i}]: ");
    let Value::Obj(members) = v else {
        return Err(invalid(format!("{at}not an object")));
    };
    exact_members(members, &["path", "archive", "size", "root_crc32c"], &at)?;
    let member = |name: &str| members.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    let bad = |what: &str| invalid(format!("{at}{what}"));
    let Some(Value::Str(path)) = member("path") else {
        return Err(bad("\"path\" is not a string"));
    };
    if !path.is_empty() {
        validate_path(path.as_bytes()).map_err(|e| bad(&format!("\"path\": {e}")))?;
    }
    let Some(Value::Str(archive)) = member("archive") else {
        return Err(bad("\"archive\" is not a string"));
    };
    if !valid_reference(archive) {
        return Err(bad(
            "\"archive\" is not a relative reference of segments of A-Z a-z 0-9 - . _ ~",
        ));
    }
    let size = member("size").and_then(|v| integer(v, MAX_SIZE));
    let Some(size) = size else {
        return Err(bad("\"size\" is not an integer from 0 to 2^53 - 1"));
    };
    let crc = member("root_crc32c").and_then(|v| integer(v, u32::MAX.into()));
    let Some(crc) = crc.and_then(|c| u32::try_from(c).ok()) else {
        return Err(bad("\"root_crc32c\" is not an integer from 0 to 2^32 - 1"));
    };
    Ok(Row {
        path: path.clone(),
        archive: archive.clone(),
        size,
        root_crc32c: crc,
    })
}

/// spec/collection.md §4: `/`-separated segments of `[A-Za-z0-9._~-]`, none empty,
/// `.` or `..`. This alone rules out absolute paths, URLs, drive letters, `\`, query
/// strings and percent-encoding.
fn valid_reference(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= MAX_REFERENCE_LEN
        && r.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        })
}

/// The URL of the archive `reference` names in a manifest read from `manifest_url`
/// (spec/collection.md §4): the fragment is dropped, the reference replaces what
/// follows the last `/` of the path, and the manifest's query string is kept.
pub fn resolve_url(manifest_url: &str, reference: &str) -> String {
    let u = manifest_url.split('#').next().unwrap_or_default();
    let (rest, query) = match u.find('?') {
        Some(i) => (
            u.get(..i).unwrap_or_default(),
            u.get(i..).unwrap_or_default(),
        ),
        None => (u, ""),
    };
    let authority = rest.find("://").map_or(0, |i| i + 3);
    let path_slash = rest
        .get(authority..)
        .and_then(|r| r.find('/'))
        .and_then(|_| rest.rfind('/'));
    match path_slash.and_then(|i| rest.get(..=i)) {
        Some(base) => format!("{base}{reference}{query}"),
        None => format!("{rest}/{reference}{query}"),
    }
}

/// The local file `reference` names in a manifest at `base` (its directory).
fn resolve_path(base: &Path, reference: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    p.extend(reference.split('/'));
    p
}

/// Reads a manifest file, refusing to read more than the largest valid one.
fn read_manifest(path: &Path) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path).map_err(|e| crate::io_at(path, e))?;
    let mut text = Vec::new();
    f.take(MAX_MANIFEST_LEN + 1)
        .read_to_end(&mut text)
        .map_err(|e| crate::io_at(path, e))?;
    Ok(text)
}

/// A directory made by the rows (`V` in spec/collection.md §7).
struct Dir {
    /// The names below it that rows make, in listing (byte) order.
    children: Vec<String>,
}

/// What the rows say, independent of any archive: who owns which path, and which
/// directories they make.
struct Layout {
    /// Row path to the index of its archive among the distinct ones.
    owners: HashMap<Vec<u8>, usize>,
    /// Every row path and its ancestors, and `""` (`V` in spec/collection.md §7). The
    /// ones that are not row paths are the rows' ancestors (`U`).
    dirs: HashMap<Vec<u8>, Dir>,
    /// The distinct archives: reference, size, root CRC.
    archives: Vec<(String, u64, u32)>,
}

impl Layout {
    /// Also checks the rules between rows (spec/collection.md §4, §6).
    fn new(m: &Manifest) -> Result<Layout> {
        let mut archives: Vec<(String, u64, u32)> = Vec::new();
        let mut by_ref: HashMap<&str, usize> = HashMap::new();
        let mut owners = HashMap::new();
        // Directory to its children; sorted here so that each directory's names come
        // out in listing order.
        let mut made: HashMap<Vec<u8>, BTreeSet<String>> = HashMap::new();
        made.insert(Vec::new(), BTreeSet::new());
        for (i, r) in m.rows.iter().enumerate() {
            // A case-insensitive collection's paths are stored folded, as its archives'
            // are, so that a reader compares them with folded input as they are.
            if m.case_insensitive && r.path.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err(invalid(format!(
                    "rows[{i}]: \"path\" {:?} has upper-case letters A-Z, which a \
                     case-insensitive collection does not allow",
                    r.path
                )));
            }
            let a = *by_ref.entry(&r.archive).or_insert_with(|| {
                archives.push((r.archive.clone(), r.size, r.root_crc32c));
                archives.len() - 1
            });
            if archives
                .get(a)
                .is_some_and(|x| (x.1, x.2) != (r.size, r.root_crc32c))
            {
                return Err(invalid(format!(
                    "rows[{i}]: archive {:?} is named with another size or root_crc32c by an earlier row",
                    r.archive
                )));
            }
            if owners.insert(r.path.as_bytes().to_vec(), a).is_some() {
                return Err(invalid(format!(
                    "rows[{i}]: another row has the same path {:?}",
                    r.path
                )));
            }
            if r.path.is_empty() {
                continue;
            }
            // Each ancestor-or-self, and the name it adds below its parent.
            let mut parent = Vec::new();
            for (end, name) in components(&r.path) {
                let key = r.path.as_bytes().get(..end).unwrap_or_default().to_vec();
                if let Some(children) = made.get_mut(&parent) {
                    children.insert(name.to_owned());
                }
                made.entry(key.clone()).or_default();
                parent = key;
            }
        }
        // Rows do not overlap (spec/collection.md §6): a row path below which the rows
        // make names is an ancestor of another row's path, so it covers that row. Equal
        // paths were refused above.
        for (i, r) in m.rows.iter().enumerate() {
            if made.get(r.path.as_bytes()).is_some_and(|c| !c.is_empty()) {
                let other = m
                    .rows
                    .iter()
                    .map(|o| o.path.as_str())
                    .find(|o| *o != r.path && covers(&r.path, o))
                    .unwrap_or_default();
                return Err(invalid(format!(
                    "rows[{i}]: path {:?} covers the path {other:?} of another row; rows \
                     must not overlap (a root row \"\" must be the only row)",
                    r.path
                )));
            }
        }
        let dirs = made
            .into_iter()
            .map(|(k, children)| {
                let children = children.into_iter().collect();
                (k, Dir { children })
            })
            .collect();
        Ok(Layout {
            owners,
            dirs,
            archives,
        })
    }

    /// The archive of the row covering the path `k` (spec §7 `owner`; rows do not
    /// overlap, so there is at most one), or `None` if no row covers it. Looks up `k`
    /// and each of its ancestors: one hash lookup per component.
    fn owner(&self, k: &[u8]) -> Option<usize> {
        let owners = &self.owners;
        if let Some(&m) = owners.get(k) {
            return Some(m);
        }
        let mut end = k.len();
        while let Some(slash) = k
            .get(..end)
            .and_then(|p| p.iter().rposition(|&b| b == b'/'))
        {
            if let Some(&m) = k.get(..slash).and_then(|p| owners.get(p)) {
                return Some(m);
            }
            end = slash;
        }
        if k.is_empty() {
            None
        } else {
            owners.get(&b""[..]).copied()
        }
    }
}

/// Whether `q` covers `p` (spec/collection.md §1): `q` is `""`, equals `p`, or is `p`'s
/// ancestor.
fn covers(q: &str, p: &str) -> bool {
    q.is_empty()
        || p.strip_prefix(q)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `(end, name)` of each component of a non-empty path: `path[..end]` is the
/// ancestor-or-self that ends with `name`.
fn components(path: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    path.split('/').map(move |name| {
        let end = start + name.len();
        start = end + 1;
        (end, name)
    })
}

/// How the archives of a collection are opened: the same way for all of them.
enum Opener {
    Mapped(PathBuf),
    Unmapped(PathBuf, RemoteOptions, Arc<BlockCache>),
    Remote(OpenSource, RemoteOptions, Arc<BlockCache>),
}

type OpenSource = Box<dyn Fn(&str) -> Result<Box<dyn RangeSource>> + Send + Sync>;

/// One distinct archive of the collection.
struct Member {
    reference: String,
    size: u64,
    root_crc32c: u32,
    /// Held while opening, so that concurrent uses of an archive that is not open open
    /// it once.
    opening: Mutex<()>,
}

/// Where a collection keeps its open archives, chosen when it is opened by comparing
/// its number of distinct archives with the limit
/// ([`RemoteOptions::max_open_archives`]).
enum Slots {
    /// No more archives than the limit: each is opened on first use and kept until the
    /// collection is dropped. A `OnceLock` is never emptied, so lookups may lend the
    /// archive (and `get` the bytes of a mapping) for as long as the collection lives,
    /// and a lookup of an open archive takes no lock and writes nothing.
    Fixed(Vec<OnceLock<Archive>>),
    /// More archives than the limit: the least recently used are closed.
    Lru(Lru),
}

struct Lru {
    /// Per member: the open archive, if any. A lookup takes the read lock just long
    /// enough to clone the handle (an `Arc`), so lookups of one archive share the lock,
    /// lookups of different archives touch different locks, and closing it (taking it
    /// out of here) never invalidates a handle in use: the archive is freed with the
    /// last one. Lookups therefore cannot lend from it: `get` copies.
    slots: Vec<RwLock<Option<Archive>>>,
    /// Per member: the clock when the archive was last used, for choosing what to close.
    used: Vec<AtomicU64>,
    /// Members whose slot holds an archive; changed only under this lock, which only
    /// opening takes (a lookup of an open archive does not).
    open: Mutex<Vec<usize>>,
    /// Advanced by each opening; a use records its value. Not advanced by uses, so that
    /// a lookup writes to no line shared by all lookups: the least recently used is
    /// approximate between two openings, which is enough to choose what to close.
    clock: AtomicU64,
    max: usize,
}

/// An archive of the collection as a lookup holds it: lent by the collection (fixed),
/// or a handle of its own (LRU), which keeps the archive alive even if it is closed.
enum Held<'a> {
    Lent(&'a Archive),
    Own(Archive),
}

impl std::ops::Deref for Held<'_> {
    type Target = Archive;
    fn deref(&self) -> &Archive {
        match self {
            Held::Lent(a) => a,
            Held::Own(a) => a,
        }
    }
}

/// The collection backend of [`Archive`].
pub(crate) struct Collection {
    ci: bool,
    rows: usize,
    layout: Layout,
    members: Vec<Member>,
    opener: Opener,
    slots: Slots,
}

impl Collection {
    fn new(manifest: &Manifest, opener: Opener, max_open: usize) -> Result<Collection> {
        let layout = Layout::new(manifest)?;
        let n = layout.archives.len();
        let members = layout
            .archives
            .iter()
            .map(|(reference, size, crc)| Member {
                reference: reference.clone(),
                size: *size,
                root_crc32c: *crc,
                opening: Mutex::new(()),
            })
            .collect();
        let max = max_open.max(1);
        let slots = if n <= max {
            Slots::Fixed((0..n).map(|_| OnceLock::new()).collect())
        } else {
            Slots::Lru(Lru {
                slots: (0..n).map(|_| RwLock::new(None)).collect(),
                used: (0..n).map(|_| AtomicU64::new(0)).collect(),
                open: Mutex::new(Vec::new()),
                clock: AtomicU64::new(0),
                max,
            })
        };
        Ok(Collection {
            ci: manifest.case_insensitive,
            rows: manifest.rows.len(),
            layout,
            members,
            opener,
            slots,
        })
    }

    pub(crate) fn open_mapped(manifest: &Path, max_open: usize) -> Result<Collection> {
        let m = Manifest::parse(&read_manifest(manifest)?)?;
        Self::new(&m, Opener::Mapped(base_dir(manifest)?), max_open)
    }

    pub(crate) fn open_unmapped(manifest: &Path, opts: RemoteOptions) -> Result<Collection> {
        let m = Manifest::parse(&read_manifest(manifest)?)?;
        let cache = Arc::new(BlockCache::new(opts.block_cache_bytes));
        let max = opts.max_open_archives;
        Self::new(&m, Opener::Unmapped(base_dir(manifest)?, opts, cache), max)
    }

    pub(crate) fn open_remote(
        manifest: &[u8],
        open: OpenSource,
        opts: RemoteOptions,
    ) -> Result<Collection> {
        let m = Manifest::parse(manifest)?;
        let cache = Arc::new(BlockCache::new(opts.block_cache_bytes));
        Self::new(
            &m,
            Opener::Remote(open, opts, cache),
            opts.max_open_archives,
        )
    }

    pub(crate) fn case_insensitive(&self) -> bool {
        self.ci
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.opener, Opener::Mapped(_))
    }

    /// Whether the archives are kept open for the collection's life (fixed), so that
    /// lookups lend them; `false` when the least recently used are closed (LRU).
    pub(crate) fn keeps_all_open(&self) -> bool {
        matches!(self.slots, Slots::Fixed(_))
    }

    /// The archive of member `m`, opened (and checked against its row) if it is not
    /// open; with LRU, closing the least recently used ones beyond the limit.
    fn member(&self, m: usize) -> Result<Held<'_>> {
        let Some(mem) = self.members.get(m) else {
            return Err(Error::Collection(
                "no such archive in the collection".into(),
            ));
        };
        match &self.slots {
            Slots::Fixed(slots) => {
                let Some(slot) = slots.get(m) else {
                    return Err(Error::Collection(
                        "no such archive in the collection".into(),
                    ));
                };
                if let Some(a) = slot.get() {
                    return Ok(Held::Lent(a));
                }
                let _opening = mem.opening.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(a) = slot.get() {
                    return Ok(Held::Lent(a));
                }
                let a = self.open_member(m, mem)?;
                Ok(Held::Lent(slot.get_or_init(|| a)))
            }
            Slots::Lru(lru) => {
                if let Some(a) = lru.handle(m) {
                    return Ok(Held::Own(a));
                }
                let _opening = mem.opening.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(a) = lru.handle(m) {
                    return Ok(Held::Own(a));
                }
                // Opened outside the collection-wide lock: opening reads (a request,
                // for a remote archive), and other archives' openings need not wait.
                let a = self.open_member(m, mem)?;
                lru.insert(m, a.clone());
                Ok(Held::Own(a))
            }
        }
    }
    fn open_member(&self, m: usize, mem: &Member) -> Result<Archive> {
        let r = &mem.reference;
        let opened = match &self.opener {
            Opener::Mapped(base) => Archive::open_mapped(&resolve_path(base, r)),
            Opener::Unmapped(base, opts, cache) => FileSource::open(&resolve_path(base, r))
                .and_then(|s| Archive::open_remote_in(Box::new(s), *opts, cache.clone(), m)),
            Opener::Remote(open, opts, cache) => {
                open(r).and_then(|s| Archive::open_remote_in(s, *opts, cache.clone(), m))
            }
        };
        let a = opened.map_err(|e| match e {
            // A missing archive is a broken collection, not a missing entry: callers
            // (and the C ABI's CORFS_NOT_FOUND) must not take it for "no such file".
            Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => Error::Collection(
                format!("{r}: the archive named by the collection manifest is missing ({io})"),
            ),
            Error::Format(cause) => Error::Corrupt {
                at: r.clone(),
                cause,
            },
            e => e,
        })?;
        let Some(h) = a.header() else {
            return Err(Error::Collection(format!("{r}: not a single archive")));
        };
        let mismatch = |what: String| {
            Error::Collection(format!(
                "{r}: the archive does not match its row in the manifest: {what}"
            ))
        };
        if h.archive_length != mem.size {
            return Err(mismatch(format!(
                "it is {} bytes, the manifest says {}",
                h.archive_length, mem.size
            )));
        }
        if h.root.crc32c != mem.root_crc32c {
            return Err(mismatch(format!(
                "its root CRC-32C is {}, the manifest says {}",
                h.root.crc32c, mem.root_crc32c
            )));
        }
        if h.case_insensitive != self.ci {
            return Err(mismatch(format!(
                "it is case-{}, the collection is not",
                if h.case_insensitive {
                    "insensitive"
                } else {
                    "sensitive"
                }
            )));
        }
        Ok(a)
    }

    /// `path` as compared (folded in a case-insensitive collection, once, before
    /// anything else: spec/collection.md §7), or `None` if no entry can have it (it is
    /// neither `""` nor a valid path): nothing is there, and no archive is read.
    fn key<'p>(&self, path: &'p str) -> Option<Cow<'p, str>> {
        if !path.is_empty() && validate_path(path.as_bytes()).is_err() {
            return None;
        }
        Some(searched(self.ci, path))
    }

    /// The archive of the row covering `k` (spec §7 `owner`).
    fn owner(&self, k: &[u8]) -> Option<usize> {
        self.layout.owner(k)
    }

    /// Where `path` (as compared, from [`key`](Self::key)) is answered
    /// (spec/collection.md §7.1); opens the owner's archive.
    fn route(&self, k: &str) -> Result<Route<'_>> {
        if self.layout.dirs.contains_key(k.as_bytes()) {
            return Ok(Route::MadeDir);
        }
        match self.owner(k.as_bytes()) {
            Some(m) => Ok(Route::Archive(self.member(m)?)),
            None => Ok(Route::Nothing),
        }
    }

    pub(crate) fn stat(&self, path: &str) -> Result<Option<Stat>> {
        let Some(k) = self.key(path) else {
            return Ok(None);
        };
        match self.route(&k)? {
            Route::MadeDir => Ok(Some(Stat::Dir)),
            Route::Archive(a) => a.stat(&k),
            Route::Nothing => Ok(None),
        }
    }

    /// Borrowed bytes of a mapping when the archives are kept (fixed); owned bytes with
    /// LRU, where the archive may be closed once this returns (only a [`File`] keeps
    /// its archive, and so its mapping, alive).
    ///
    /// [`File`]: crate::File
    pub(crate) fn get(&self, path: &str) -> Result<Option<Cow<'_, [u8]>>> {
        let Some(k) = self.key(path) else {
            return Ok(None);
        };
        match self.route(&k)? {
            Route::Archive(Held::Lent(a)) => a.get(&k),
            Route::Archive(Held::Own(a)) => Ok(a.get(&k)?.map(|d| Cow::Owned(d.into_owned()))),
            Route::MadeDir | Route::Nothing => Ok(None),
        }
    }

    pub(crate) fn open_file(&self, path: &str) -> Result<Option<crate::File>> {
        let Some(k) = self.key(path) else {
            return Ok(None);
        };
        match self.route(&k)? {
            Route::Archive(a) => a.open_file(&k),
            Route::MadeDir | Route::Nothing => Ok(None),
        }
    }

    /// Each archive's paths go to its own `get_many`, so files close together in one
    /// archive are still fetched together.
    pub(crate) fn get_many(&self, paths: &[&str]) -> Result<Vec<Option<Cow<'_, [u8]>>>> {
        let mut out: Vec<Option<Cow<'_, [u8]>>> = paths.iter().map(|_| None).collect();
        let mut groups: BTreeMap<usize, (Vec<usize>, Vec<&str>)> = BTreeMap::new();
        for (i, &p) in paths.iter().enumerate() {
            let Some(k) = self.key(p) else { continue };
            if self.layout.dirs.contains_key(k.as_bytes()) {
                continue;
            }
            // The archive folds `p` itself, as this did.
            if let Some(m) = self.owner(k.as_bytes()) {
                let g = groups.entry(m).or_default();
                g.0.push(i);
                g.1.push(p);
            }
        }
        for (m, (at, ps)) in groups {
            let got = match self.member(m)? {
                Held::Lent(a) => a.get_many(&ps)?,
                // Owned, as in `get`.
                Held::Own(a) => a
                    .get_many(&ps)?
                    .into_iter()
                    .map(|d| d.map(|d| Cow::Owned(d.into_owned())))
                    .collect(),
            };
            for (i, d) in at.into_iter().zip(got) {
                if let Some(slot) = out.get_mut(i) {
                    *slot = d;
                }
            }
        }
        Ok(out)
    }

    /// The path as compared, if something is there (spec/collection.md §7.4): rows
    /// and archives keep no other spelling.
    pub(crate) fn stored_path(&self, path: &str) -> Result<Option<String>> {
        let Some(k) = self.key(path) else {
            return Ok(None);
        };
        Ok(self.stat(&k)?.map(|_| k.into_owned()))
    }

    pub(crate) fn list<B>(
        &self,
        dir: &str,
        kinds: Option<Kind>,
        after: Option<(&str, Kind)>,
        mut f: impl FnMut(&str, Stat) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        if !dir.is_empty() {
            validate_path(dir.as_bytes())?;
        }
        // Before any archive is opened, as for an invalid `dir`.
        crate::index::check_after(after)?;
        let ci = self.ci;
        let dir = searched(ci, dir);
        let after_name = after.map(|(a, k)| (searched(ci, a), k));
        let after = after_name.as_ref().map(|(a, k)| (&**a, *k));
        let k = dir.as_bytes();
        // An ancestor of rows (`U`, spec/collection.md §7.2): the names the rows make,
        // all directories, and no archive is read. Rows do not overlap, so no archive
        // has anything here to add.
        if let (false, Some(d)) = (self.layout.owners.contains_key(k), self.layout.dirs.get(k)) {
            if kinds == Some(Kind::File) {
                return Ok(ControlFlow::Continue(()));
            }
            // Directories come after every file, so resuming after a file lists them all.
            let start = match after {
                Some((a, Kind::Dir)) => d.children.partition_point(|m| m.as_str() <= a),
                _ => 0,
            };
            for name in d.children.get(start..).unwrap_or_default() {
                if let ControlFlow::Break(b) = f(name, Stat::Dir) {
                    return Ok(ControlFlow::Break(b));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        // A row's path or below it: its archive alone. A row path the archive lacks (or
        // holds as a file) lists nothing, as the archive's own listing does.
        match self.owner(k) {
            Some(m) => self.member(m)?.list_single(&dir, kinds, after, f),
            None => Ok(ControlFlow::Continue(())),
        }
    }

    pub(crate) fn read_dir(&self, dir: &str) -> Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        self.list(dir, None, None, |name, stat| {
            out.push(DirEntry {
                name: name.to_owned(),
                stat,
            });
            ControlFlow::<Infallible>::Continue(())
        })?;
        Ok(out)
    }
}

impl Lru {
    /// The open archive of member `m`, marked as used now; `None` if it is closed.
    fn handle(&self, m: usize) -> Option<Archive> {
        let a = self
            .slots
            .get(m)?
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        if let Some(used) = self.used.get(m) {
            let now = self.clock.load(Ordering::Relaxed);
            // Written only when it changes: repeated lookups leave the line shared.
            if used.load(Ordering::Relaxed) != now {
                used.store(now, Ordering::Relaxed);
            }
        }
        Some(a)
    }

    /// Puts the just opened archive of member `m` in its slot, first closing the least
    /// recently used ones while `max` are open.
    fn insert(&self, m: usize, a: Archive) {
        let used = |i: usize| self.used.get(i).map(|u| u.load(Ordering::Relaxed));
        let mut closed = Vec::new();
        {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            while open.len() >= self.max {
                let lru = open.iter().enumerate().min_by_key(|&(_, &i)| used(i));
                let Some((at, _)) = lru else { break };
                let v = open.swap_remove(at);
                if let Some(slot) = self.slots.get(v) {
                    closed.push(slot.write().unwrap_or_else(PoisonError::into_inner).take());
                }
            }
            let now = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(u) = self.used.get(m) {
                u.store(now, Ordering::Relaxed);
            }
            if let Some(slot) = self.slots.get(m) {
                *slot.write().unwrap_or_else(PoisonError::into_inner) = Some(a);
                open.push(m);
            }
        }
        // The closed archives are freed (unmapped, closed) here, outside the lock,
        // unless a lookup or a `File` still holds them.
        drop(closed);
    }
}

enum Route<'a> {
    /// A directory the rows make: no archive is read.
    MadeDir,
    /// The owner's archive answers.
    Archive(Held<'a>),
    /// No row covers the path, or no entry can have it.
    Nothing,
}

/// The directory a manifest's references are relative to, made absolute now: archives
/// are opened later (on first use, and again after the LRU closed them), and a relative
/// path would then be resolved against whatever the working directory has become.
/// `absolute`, not `canonicalize`: it keeps the path as given (symbolic links and `..`
/// left to the OS, as they were when the manifest was read) without touching the file
/// system again.
fn base_dir(manifest: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(manifest).map_err(|e| crate::io_at(manifest, e))?;
    Ok(full.parent().map(Path::to_path_buf).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_resolve_as_the_spec_says() {
        let cases = [
            (
                "https://example.com/maps/world.corfs.json",
                "base-v1.corfs",
                "https://example.com/maps/base-v1.corfs",
            ),
            (
                "https://example.com/maps/world.corfs.json?sv=1&sig=x",
                "r/14.corfs",
                "https://example.com/maps/r/14.corfs?sv=1&sig=x",
            ),
            (
                "https://example.com/maps/world.corfs.json#top",
                "a.corfs",
                "https://example.com/maps/a.corfs",
            ),
            (
                "https://example.com/maps/?m=1",
                "a.corfs",
                "https://example.com/maps/a.corfs?m=1",
            ),
            (
                "https://example.com",
                "a.corfs",
                "https://example.com/a.corfs",
            ),
            (
                "https://example.com?q",
                "a.corfs",
                "https://example.com/a.corfs?q",
            ),
            (
                "http://h:8080/a/b/m.json?x=/y#f?g",
                "c.corfs",
                "http://h:8080/a/b/c.corfs?x=/y",
            ),
        ];
        for (m, r, want) in cases {
            assert_eq!(resolve_url(m, r), want, "{m} + {r}");
        }
    }

    #[test]
    fn references() {
        for ok in ["a.corfs", "v2/r-14_x~1.corfs", "A/B/c", "..a", "a.."] {
            assert!(valid_reference(ok), "{ok}");
        }
        let long = "a".repeat(MAX_REFERENCE_LEN + 1);
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "a/../b",
            "./a",
            "a\\b",
            "C:a",
            "http://h/a",
            "a b",
            "a%20b",
            "a?b",
            "a#b",
            "日本",
            long.as_str(),
        ] {
            assert!(!valid_reference(bad), "{bad}");
        }
    }
}
