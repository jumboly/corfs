//! Archives opened by URL (stage 3a): which URLs are accepted, the request counter that
//! wraps `corfs::remote::HttpSource`, and how its failures are told apart.
//!
//! Rules (docs/viewer-plan.md §3 段階 3a):
//! - `http://` and `https://` only, no authentication (credentials in the URL are
//!   refused, there is no header). Any other `scheme://` is refused with `InvalidUrl`.
//! - A fragment (`#…`) is dropped: it never reaches a server and is not part of the
//!   object's name.
//! - A URL with a query string is never written to disk (`recent.json`,
//!   `settings.json`): a presigned URL carries its credentials there. [`has_query`].
//! - All HTTP happens here, on the Rust side; the WebView only sees `corfs:` URLs.

use crate::error::{AppError, AppResult, ErrorKind};
use corfs::Archive;
use corfs::remote::{HttpSource, RangeSource, RemoteOptions};
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Connecting gives up after this. Long enough for a slow DNS lookup or TLS handshake,
/// short enough that a wrong host name is reported while the user still waits for it.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One whole request (connect, headers, body). Most are index blocks (at most a few
/// hundred KiB) or a preview's first 64 KiB; the largest is a whole image of up to
/// `protocol::MAX_BODY`, which a slow link may not finish in time (it then fails
/// with `HttpTimeout` instead of hanging).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// `scheme://…` with a syntactically valid scheme (RFC 3986 §3.1). Used to tell a
/// URL from a local path in the recent list and the last session; whether the scheme
/// is supported is [`normalize`]'s question.
pub fn is_url(s: &str) -> bool {
    let Some((scheme, _)) = s.trim_start().split_once("://") else {
        return false;
    };
    let mut b = scheme.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphabetic())
        && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
}

/// Whether `url` must stay off the disk (see the module rules).
pub fn has_query(url: &str) -> bool {
    url.contains('?')
}

/// The URL as the viewer keeps and shows it: trimmed, fragment dropped. Refuses what
/// the viewer does not support with `InvalidUrl`. The full syntax check is
/// `HttpSource`'s, at open.
pub fn normalize(input: &str) -> AppResult<String> {
    let bad = |why: &str| AppError::new(ErrorKind::InvalidUrl, why.to_owned());
    let s = input.trim();
    if !is_url(s) {
        return Err(bad("not a URL (it must start with http:// or https://)"));
    }
    let s = s.split_once('#').map_or(s, |(u, _)| u);
    let (scheme, rest) = s.split_once("://").unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(bad("only http:// and https:// URLs are supported"));
    }
    // Spaces and control characters are not URL characters; a pasted line break or
    // tab would otherwise travel into the request line.
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("the URL contains spaces or control characters"));
    }
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(bad("the URL has no host"));
    }
    // `user:password@host`: authentication is not supported, and the URL would be
    // stored in the recent list with the password in it.
    if authority.contains('@') {
        return Err(bad("URLs with a user name or password are not supported"));
    }
    Ok(format!("{}://{rest}", scheme.to_ascii_lowercase()))
}

/// Requests made and bytes received by one remote archive, as counted around the
/// library's source: a request is one `read_range` / `read_prefix` call (or the
/// manifest's `get_all`). Retries inside `HttpSource` (at most two, after a 5xx or a
/// transport error) are not visible from here, nor are the library's block-cache hits.
#[derive(Debug, Default)]
pub struct Stats {
    requests: AtomicU64,
    bytes: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StatsView {
    pub requests: u64,
    pub bytes: u64,
}

impl Stats {
    pub fn view(&self) -> StatsView {
        StatsView {
            requests: self.requests.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }

    fn record(&self, got: &corfs::Result<Vec<u8>>) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if let Ok(b) = got {
            self.bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
    }
}

/// A `RangeSource` that counts what passes through it.
struct Counted<S> {
    inner: S,
    stats: Arc<Stats>,
}

impl<S: RangeSource> RangeSource for Counted<S> {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        let r = self.inner.read_range(offset, len);
        self.stats.record(&r);
        r
    }

    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        let r = self.inner.read_prefix(max_len);
        self.stats.record(&r);
        r
    }

    // Must be passed on: `Archive::open_remote` compares it with the header's length.
    fn total_len(&self) -> Option<u64> {
        self.inner.total_len()
    }
}

/// Opens the archive at `url` (already [`normalize`]d). Blocks for the first request.
pub fn open(url: &str) -> AppResult<(Archive, Arc<Stats>)> {
    open_source(http(url)?)
}

/// Whether a path or URL names a collection manifest rather than an archive: it ends
/// in `.json`, ASCII case ignored; a URL (anything with `://`) is looked at before its
/// first `?` or `#`, while in a file path those are plain characters (the rule of
/// spec/collection.md §2, shared with the CLI). Decided by name so that opening needs
/// no extra read and a recent entry reopens the same way.
pub fn is_manifest(path_or_url: &str) -> bool {
    let name = if path_or_url.contains("://") {
        path_or_url.split(['?', '#']).next().unwrap_or_default()
    } else {
        path_or_url
    };
    name.len() >= 5
        && name
            .get(name.len() - 5..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".json"))
}

fn http(url: &str) -> AppResult<HttpSource> {
    HttpSource::with_timeouts(url, CONNECT_TIMEOUT, REQUEST_TIMEOUT).map_err(|e| {
        // The URL parser's verdict (`InvalidInput`), not a failed request.
        AppError::new(ErrorKind::InvalidUrl, e.to_string())
    })
}

/// Opens the collection whose manifest is at `url` (already [`normalize`]d): one
/// request for the manifest; its archives are opened on first use, each through a
/// counted source, so the counters cover the whole collection. Also returns the
/// manifest's fingerprint, `collection:<length>:<CRC-32C>` (no extra request).
pub fn open_collection(url: &str) -> AppResult<(Archive, Arc<Stats>, String)> {
    let stats = Arc::new(Stats::default());
    // A plain GET, as the library's `open_collection_url` does, so a server that answers
    // it with 200 (ignoring Range, or compressing) serves the manifest; one more byte
    // than the largest valid manifest, so a larger one is refused.
    let text = http(url)?.get_all(corfs::collection::MAX_MANIFEST_LEN + 1);
    stats.record(&text);
    let text = text?;
    let fingerprint = format!(
        "collection:{}:{:08x}",
        text.len(),
        corfs_core::crc32c(&text)
    );
    let (base, counter) = (url.to_owned(), stats.clone());
    let archive = Archive::open_collection_remote(
        &text,
        move |r| {
            Ok(Counted {
                inner: http(&corfs::collection::resolve_url(&base, r))
                    .map_err(|e| corfs::Error::InvalidInput(e.message))?,
                stats: counter.clone(),
            })
        },
        RemoteOptions::for_collection(),
    )?;
    Ok((archive, stats, fingerprint))
}

fn open_source(source: impl RangeSource + 'static) -> AppResult<(Archive, Arc<Stats>)> {
    let stats = Arc::new(Stats::default());
    let counted = Counted {
        inner: source,
        stats: stats.clone(),
    };
    let archive = Archive::open_remote(counted, RemoteOptions::default())?;
    Ok((archive, stats))
}

/// The kind of a failed request. `corfs::Error::Remote` carries only a message (the
/// `HttpSource` wording, see `crates/corfs/src/remote/http.rs`, with ureq's error text
/// for transport failures), so the kinds are told apart by that text. Anything not
/// recognised is the general `Http`, still shown with the full message.
pub fn classify(message: &str) -> ErrorKind {
    let m = message.to_ascii_lowercase();
    // `HTTP <code>` with the code not followed by another digit.
    let status = |codes: &[&str]| {
        codes.iter().any(|c| {
            let pat = format!("http {c}");
            m.match_indices(&pat).any(|(i, _)| {
                !m.as_bytes()
                    .get(i + pat.len())
                    .is_some_and(u8::is_ascii_digit)
            })
        })
    };
    if m.contains("ignored the range request") {
        ErrorKind::HttpNoRange
    } else if m.contains("archive changed on the server") {
        ErrorKind::Changed
    } else if status(&["404", "410"]) {
        ErrorKind::HttpNotFound
    } else if status(&["401", "403"]) {
        ErrorKind::HttpDenied
    } else if m.contains("timeout") || m.contains("timed out") {
        ErrorKind::HttpTimeout
    } else if m.contains("connection failed")
        || m.contains("host not found")
        || m.contains("connection refused")
        || m.contains("dns")
    {
        ErrorKind::HttpUnreachable
    } else {
        ErrorKind::Http
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rangeserver::Server;
    use crate::testutil::pack;

    #[test]
    fn urls() {
        assert!(is_url("https://a/b.corfs"));
        assert!(is_url("s3://bucket/key"));
        assert!(is_url("  HTTP://a"));
        assert!(!is_url("/data/a.corfs"));
        assert!(!is_url("C:\\data\\a.corfs"));
        assert!(!is_url("a/b://c"), "a path segment is not a scheme");
        assert!(!is_url("://x"));
        assert_eq!(
            normalize(" HTTPS://Example.com/a.corfs#frag ").unwrap(),
            "https://Example.com/a.corfs"
        );
        assert_eq!(
            normalize("http://h:8080/a.corfs?X-Sig=1&b=2#f").unwrap(),
            "http://h:8080/a.corfs?X-Sig=1&b=2"
        );
        for bad in [
            "s3://bucket/a.corfs",
            "ftp://h/a.corfs",
            "file:///data/a.corfs",
            "example.com/a.corfs",
            "/data/a.corfs",
            "http://",
            "http:///a.corfs",
            "https://user:pw@h/a.corfs",
            "https://h/a b.corfs",
            "https://h/a\n.corfs",
            "",
        ] {
            assert_eq!(
                normalize(bad).unwrap_err().kind,
                ErrorKind::InvalidUrl,
                "{bad:?}"
            );
        }
        assert!(has_query("https://h/a.corfs?sig=1"));
        assert!(!has_query("https://h/a.corfs"));
    }

    #[test]
    fn manifests_are_told_by_name() {
        for yes in [
            "/d/world.corfs.json",
            "m.JSON",
            "https://h/m.corfs.json?sig=1",
            "https://h/m.json#x",
            "/d/a#1.corfs.json",
            "/d/a?b.json",
        ] {
            assert!(is_manifest(yes), "{yes}");
        }
        for no in [
            "/d/a.corfs",
            "https://h/a.corfs?x=.json",
            "https://h/a.corfs#.json",
            "json",
            "/d/.jsonx",
            "/d/a.json#x",
        ] {
            assert!(!is_manifest(no), "{no}");
        }
    }

    /// A collection by URL: one request opens it (the manifest), the counters cover
    /// every archive, the query string reaches the archives, and the scans are refused.
    #[test]
    fn a_collection_by_url() {
        let dir = tempfile::tempdir().unwrap();
        // Rows do not overlap (spec/collection.md): each archive owns one subtree.
        let a = pack(dir.path(), "a.corfs", &[("a/x.txt", b"ax")], false);
        let b = pack(dir.path(), "b.corfs", &[("b/y.txt", b"by")], false);
        let m =
            crate::testutil::manifest(dir.path(), "m.corfs.json", &[("a", &a), ("b", &b)], false);
        let s = Server::start(m.clone());
        let reg = crate::registry::Registry::default();
        let url = format!("{}?tok=1", s.url("m.corfs.json"));
        let (id, info) = reg.open_url(&url, None).unwrap();
        assert!(info.remote && !info.scannable);
        assert_eq!(info.collection_rows, Some(2));
        assert!(info.fingerprint.starts_with("collection:"));
        let o = reg.get(id).unwrap();
        assert_eq!(o.stats().unwrap().requests, 1, "the manifest only");
        assert_eq!(
            o.archive.get("a/x.txt").unwrap().as_deref(),
            Some(&b"ax"[..])
        );
        assert_eq!(
            o.archive.get("b/y.txt").unwrap().as_deref(),
            Some(&b"by"[..])
        );
        assert_eq!(s.requests(), o.stats().unwrap().requests);
        assert_eq!(
            crate::source::local(&o.archive).err().unwrap().kind,
            ErrorKind::NotForRemote
        );
        // A manifest answered with 200 (Range ignored) opens too: it is read whole.
        reg.open_url(&s.url("norange/m.corfs.json"), None).unwrap();
        // The same manifest reopens; another does not.
        reg.open_url(&url, Some(&info.fingerprint)).unwrap();
        assert_eq!(
            reg.open_url(&url, Some("collection:1:00000000"))
                .unwrap_err()
                .kind,
            ErrorKind::Changed
        );
    }

    #[test]
    fn failures_are_told_apart() {
        use ErrorKind::*;
        for (msg, kind) in [
            ("bytes 0-65535: HTTP 404", HttpNotFound),
            ("bytes 0-65535: HTTP 410", HttpNotFound),
            ("bytes 0-65535: HTTP 403", HttpDenied),
            ("bytes 0-65535: HTTP 401", HttpDenied),
            (
                "bytes 0-65535: server ignored the Range request (HTTP 200)",
                HttpNoRange,
            ),
            ("bytes 0-9: timeout: global", HttpTimeout),
            (
                "bytes 0-9: io: Connection refused (os error 61)",
                HttpUnreachable,
            ),
            ("bytes 0-9: host not found", HttpUnreachable),
            ("bytes 0-9: connection failed", HttpUnreachable),
            ("bytes 0-9: archive changed on the server (412)", Changed),
            ("bytes 0-9: HTTP 503", Http),
            ("bytes 0-9: HTTP 4040", Http),
            ("bytes 0-9: Content-Range None does not match", Http),
        ] {
            assert_eq!(classify(msg), kind, "{msg}");
        }
    }

    /// Real requests against the local server: the kinds the user sees for the
    /// failures the plan names (unreachable, 404, Range ignored, timeout).
    #[test]
    fn real_failures_have_their_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("a.txt", b"hello")], false);
        let s = Server::start(p);
        let kind = |url: &str| open(url).err().map(|e| e.kind);
        assert!(open(&s.url("a.corfs")).is_ok());
        assert_eq!(kind(&s.url("nope.corfs")), Some(ErrorKind::HttpNotFound));
        assert_eq!(
            kind(&s.url("norange/a.corfs")),
            Some(ErrorKind::HttpNoRange)
        );
        // A port nothing listens on: bind one, then let it go.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        assert_eq!(
            kind(&format!("http://127.0.0.1:{port}/a.corfs")),
            Some(ErrorKind::HttpUnreachable)
        );
        // Timeout: the server never answers; a short request timeout keeps this fast.
        let http = HttpSource::with_timeouts(
            &s.url("stall/a.corfs"),
            Duration::from_secs(2),
            Duration::from_millis(300),
        )
        .unwrap();
        assert_eq!(
            open_source(http).err().map(|e| e.kind),
            Some(ErrorKind::HttpTimeout)
        );
    }

    use crate::listing;
    use crate::registry::Registry;

    fn get(reg: &Registry, uri: &str, range: Option<&str>) -> tauri::http::Response<Vec<u8>> {
        let mut b = tauri::http::Request::builder().method("GET").uri(uri);
        if let Some(r) = range {
            b = b.header("range", r);
        }
        crate::protocol::handle(reg, &b.body(Vec::new()).unwrap())
    }

    /// Opening, a listing page, a preview's partial read and the refusal of the scans,
    /// through the same functions the commands call, with the requests counted. Packed
    /// with `pack_dir`'s defaults (64 KiB blocks, root reserved after the header), as a
    /// real archive would be.
    #[test]
    fn a_remote_archive_through_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let big: Vec<u8> = (0..(1u32 << 20)).map(|i| (i % 251) as u8).collect();
        for (rel, data) in [
            ("img/big.png", &big[..]),
            ("t/note.txt", "メモ\n".as_bytes()),
        ] {
            std::fs::create_dir_all(src.join(rel).parent().unwrap()).unwrap();
            std::fs::write(src.join(rel), data).unwrap();
        }
        std::fs::create_dir_all(src.join("many")).unwrap();
        for i in 0..3000 {
            std::fs::write(src.join(format!("many/f{i:05}.txt")), b"x").unwrap();
        }
        let p = dir.path().join("a.corfs");
        corfs::pack_dir(&src, &p, corfs::WriteOptions::default()).unwrap();
        let s = Server::start(p.clone());
        let reg = Registry::default();
        let (id, info) = reg
            .open_url(&format!("{}#ignored", s.url("a.corfs")), None)
            .unwrap();
        let o = reg.get(id).unwrap();
        let stats = || o.stats().unwrap();
        assert!(info.remote);
        assert_eq!(info.path, s.url("a.corfs"), "fragment dropped");
        assert_eq!(info.file_count, Some(3002));
        assert_eq!(
            info.gdal_prefix.as_deref(),
            Some(format!("/vsicorfs//vsicurl/{}", s.url("a.corfs")).as_str())
        );
        // One request opens it (header and root in the first 64 KiB).
        assert_eq!(stats().requests, 1, "open");
        assert_eq!(s.requests(), 1, "the server agrees");

        // The scans need a local archive; the commands ask `local()` first.
        assert_eq!(
            crate::source::local(&o.archive).err().unwrap().kind,
            ErrorKind::NotForRemote
        );

        // A preview's Range through the `corfs:` scheme fetches that range only.
        let st = listing::stat(&o.archive, "img/big.png").unwrap();
        assert_eq!(st.len, Some(1 << 20));
        let before = stats();
        let r = get(
            &reg,
            &format!("corfs://localhost/{id}%2Fimg%2Fbig.png"),
            Some("bytes=1000-1015"),
        );
        assert_eq!(r.status(), 206);
        assert_eq!(r.body(), &big[1000..1016]);
        assert_eq!(
            stats().requests - before.requests,
            1,
            "one request for the range"
        );
        assert_eq!(stats().bytes - before.bytes, 16, "exactly the range");
        // A whole small file (no Range) is one request of its length (its index block
        // is fetched by the stat that a selection makes first).
        listing::stat(&o.archive, "t/note.txt").unwrap();
        let before = stats();
        let r = get(
            &reg,
            &format!("corfs://localhost/{id}%2Ft%2Fnote.txt"),
            None,
        );
        assert_eq!(r.status(), 200);
        assert_eq!(r.body(), "メモ\n".as_bytes());
        assert_eq!(stats().bytes - before.bytes, "メモ\n".len() as u64);

        // `source::read` (the stat's head and the save) is bounded the same way.
        let before = stats();
        let body = o.archive.open_file("img/big.png").unwrap().unwrap();
        let head =
            crate::source::read(&body, 0, crate::preview::TEXT_PREVIEW_BYTES as u64).unwrap();
        assert_eq!(head, &big[..64 << 10]);
        assert_eq!(stats().requests - before.requests, 1);
        assert_eq!(stats().bytes - before.bytes, 64 << 10);

        // Reopening with the fingerprint works; another one is refused.
        assert!(
            reg.open_url(&s.url("a.corfs"), Some(&info.fingerprint))
                .is_ok()
        );
        assert_eq!(
            reg.open_url(&s.url("a.corfs"), Some("remote:1:00000000"))
                .unwrap_err()
                .kind,
            ErrorKind::Changed
        );
        // A local archive has no remote statistics.
        let (lid, _) = reg.open(&p, None).unwrap();
        assert!(reg.get(lid).unwrap().stats().is_none());
        assert!(reg.get(lid).unwrap().archive.can_scan());
    }

    /// One page of a large directory reads the blocks that hold that page, not the
    /// directory. 20,000 entries with the default 64 KiB blocks.
    #[test]
    fn a_listing_page_reads_only_its_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..20_000).map(|i| format!("d/tile_{i:06}.png")).collect();
        let f: Vec<&str> = files.iter().map(String::as_str).collect();
        let p = crate::testutil::write_entries(dir.path(), "l.corfs", &f, &[], false, 64 << 10);
        let s = Server::start(p);
        let reg = Registry::default();
        let (id, info) = reg.open_url(&s.url("l.corfs"), None).unwrap();
        let o = reg.get(id).unwrap();
        let before = o.stats().unwrap();
        let page = listing::list_dir(&o.archive, "d", None, 500, false).unwrap();
        assert_eq!(page.entries.len(), 500);
        let after = o.stats().unwrap();
        let used = after.requests - before.requests;
        eprintln!(
            "count: {} index blocks; first page of 500: {used} requests, {} bytes",
            info.block_count.unwrap(),
            after.bytes - before.bytes
        );
        assert!(
            info.block_count.unwrap() >= 8,
            "the directory spans many blocks"
        );
        // Folders come first, and the subdirectory range lies after every file of the
        // directory in key order (another block here): one request for it, one for the
        // block holding the first files.
        assert_eq!(used, 2, "the folder range and the first page's block");
        // The next page continues in the cached block or the one after it.
        let before = o.stats().unwrap();
        listing::list_dir(&o.archive, "d", page.next.as_ref(), 500, false).unwrap();
        assert!(o.stats().unwrap().requests - before.requests <= 1);
    }

    #[test]
    fn query_urls_need_braces_for_gdal_and_open_like_others() {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(dir.path(), "a.corfs", &[("a.txt", b"hello")], false);
        let s = Server::start(p);
        let url = format!("{}?X-Amz-Signature=abc", s.url("a.corfs"));
        let (_, info) = Registry::default().open_url(&url, None).unwrap();
        assert_eq!(info.path, url);
        assert_eq!(
            info.gdal_prefix.as_deref(),
            Some(format!("/vsicorfs/{{/vsicurl/{url}}}").as_str())
        );
    }

    /// Requests and bytes to read a directory of `SORT_LIMIT` entries whole for sorting
    /// (`sorted::load`), with the writer's default block size. A count, not a timing.
    #[test]
    #[ignore = "writes a 100,000-entry archive; run with --ignored count_sort_load --nocapture"]
    fn count_sort_load() {
        let dir = tempfile::tempdir().unwrap();
        let n = crate::sorted::SORT_LIMIT;
        let files: Vec<String> = (0..n).map(|i| format!("d/tile_{i:06}.png")).collect();
        let f: Vec<&str> = files.iter().map(String::as_str).collect();
        let p = crate::testutil::write_entries(dir.path(), "s.corfs", &f, &[], false, 64 << 10);
        let len = std::fs::metadata(&p).unwrap().len();
        let s = Server::start(p);
        let reg = Registry::default();
        let (id, info) = reg.open_url(&s.url("s.corfs"), None).unwrap();
        let o = reg.get(id).unwrap();
        let open = o.stats().unwrap();
        let entries = crate::sorted::load(&o.archive, "d", n).unwrap().unwrap();
        assert_eq!(entries.len(), n);
        let after = o.stats().unwrap();
        eprintln!(
            "count: archive {len} bytes, {} index blocks, index {} bytes; \
             load {n} entries for sorting: {} requests, {} bytes",
            info.block_count.unwrap(),
            info.index_bytes.unwrap(),
            after.requests - open.requests,
            after.bytes - open.bytes,
        );
        // Every block holding the directory once, nothing more.
        assert!(after.requests - open.requests <= info.block_count.unwrap() as u64);
    }
}
