//! `HttpSource` against a tiny local HTTP/1.1 server with switchable faults.
#![cfg(feature = "http")]

use corfs::remote::{HttpSource, RangeSource, RemoteOptions};
use corfs::{Archive, ArchiveWriter, Error, WriteOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// `200` with the whole object.
    IgnoreRange,
    /// `Content-Range` one byte off.
    WrongContentRange,
    /// One byte missing, close-delimited (no `Content-Length`).
    ShortBody,
    /// Extra bytes with a matching `Content-Length`.
    LongBody,
    /// Extra bytes, close-delimited.
    LongBodyNoLength,
    /// Respond with `status` for the next `times` requests.
    Status {
        status: u16,
        times: u32,
    },
    /// Never answer.
    Stall,
    /// Serve the current object even if `If-Match` does not match it.
    IgnoreIfMatch,
    /// One byte less than asked for (and than the object has), labelled consistently.
    CutRange,
}

struct State {
    data: Vec<u8>,
    etag: Option<String>,
    fault: Fault,
    /// `(Range, If-Match)` of every request.
    log: Vec<(Option<String>, Option<String>)>,
}

struct Server {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Server {
    fn start(data: Vec<u8>, etag: Option<&str>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            data,
            etag: etag.map(str::to_owned),
            fault: Fault::None,
            log: Vec::new(),
        }));
        let s = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let s = s.clone();
                std::thread::spawn(move || handle(stream, &s));
            }
        });
        Server { addr, state }
    }

    fn url(&self) -> String {
        format!("http://{}/x.corfs", self.addr)
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    fn take_log(&self) -> Vec<(Option<String>, Option<String>)> {
        std::mem::take(&mut self.state.lock().unwrap().log)
    }

    /// Short timeouts so the stall test is fast.
    fn source(&self) -> HttpSource {
        HttpSource::with_timeouts(
            &self.url(),
            Duration::from_secs(2),
            Duration::from_millis(300),
        )
        .unwrap()
    }
}

/// One request per connection (`Connection: close`) keeps the server trivial.
fn handle(stream: TcpStream, state: &Mutex<State>) {
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let (mut range, mut if_match) = (None, None);
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            match k.to_ascii_lowercase().as_str() {
                "range" => range = Some(v.trim().to_owned()),
                "if-match" => if_match = Some(v.trim().to_owned()),
                _ => {}
            }
        }
    }
    let (status, headers, body) = {
        let mut st = state.lock().unwrap();
        st.log.push((range.clone(), if_match.clone()));
        respond(&mut st, range, if_match)
    };
    if status == 0 {
        std::thread::sleep(Duration::from_secs(5));
        return;
    }
    let mut w = stream;
    let mut head = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = w.write_all(head.as_bytes());
    let _ = w.write_all(&body);
}

type Response = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn respond(st: &mut State, range: Option<String>, if_match: Option<String>) -> Response {
    let fault = st.fault;
    let mut headers = Vec::new();
    if let Some(tag) = &st.etag {
        headers.push(("ETag", tag.clone()));
    }
    if fault == Fault::Stall {
        return (0, headers, vec![]);
    }
    if let Fault::Status { status, times } = fault {
        if times > 0 {
            st.fault = Fault::Status {
                status,
                times: times - 1,
            };
            headers.push(("Content-Length", "0".into()));
            return (status, headers, vec![]);
        }
    }
    if let (Some(im), Some(tag)) = (&if_match, &st.etag) {
        if fault != Fault::IgnoreIfMatch && im != tag {
            headers.push(("Content-Length", "0".into()));
            return (412, headers, vec![]);
        }
    }
    let total = st.data.len();
    // A plain GET (no Range) is answered whole, as any server does.
    if fault == Fault::IgnoreRange || range.is_none() {
        headers.push(("Content-Length", total.to_string()));
        return (200, headers, st.data.clone());
    }
    let parsed = range.as_deref().and_then(|r| {
        let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
    });
    // As RFC 9110: a range running past the end is cut there; one starting past the
    // end (any range of an empty object) is unsatisfiable.
    let Some((a, b)) = parsed
        .filter(|&(a, b)| a <= b && a < total)
        .map(|(a, b)| (a, b.min(total - 1)))
    else {
        headers.push(("Content-Range", format!("bytes */{total}")));
        headers.push(("Content-Length", "0".into()));
        return (416, headers, vec![]);
    };
    let b = if fault == Fault::CutRange && b > a {
        b - 1
    } else {
        b
    };
    let mut body = st.data[a..=b].to_vec();
    let shown_a = if fault == Fault::WrongContentRange {
        a + 1
    } else {
        a
    };
    headers.push(("Content-Range", format!("bytes {shown_a}-{b}/{total}")));
    match fault {
        Fault::ShortBody => {
            body.pop();
        }
        Fault::LongBody | Fault::LongBodyNoLength => body.extend_from_slice(b"EXTRA"),
        _ => {}
    }
    if !matches!(fault, Fault::ShortBody | Fault::LongBodyNoLength) {
        headers.push(("Content-Length", body.len().to_string()));
    }
    (206, headers, body)
}

fn data(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + 3) as u8).collect()
}

fn remote_err(r: corfs::Result<Vec<u8>>) -> String {
    match r {
        Err(Error::Remote(s)) => s,
        other => panic!("expected Error::Remote, got {other:?}"),
    }
}

#[test]
fn serves_exact_ranges_and_sends_if_match() {
    let srv = Server::start(data(1000), Some("\"v1\""));
    let s = srv.source();
    assert_eq!(s.total_len(), None, "unknown before the first response");
    assert_eq!(s.read_range(0, 64).unwrap(), data(1000)[..64]);
    assert_eq!(s.total_len(), Some(1000), "from Content-Range");
    assert_eq!(s.read_range(990, 10).unwrap(), data(1000)[990..]);
    assert_eq!(s.read_range(5, 0).unwrap(), Vec::<u8>::new());
    let log = srv.take_log();
    assert_eq!(log.len(), 2, "no request for an empty range");
    assert_eq!(log[0], (Some("bytes=0-63".into()), None));
    assert_eq!(
        log[1],
        (Some("bytes=990-999".into()), Some("\"v1\"".into()))
    );
    // Running past the end: the server cuts the range, which `read_range` refuses.
    assert!(remote_err(s.read_range(995, 10)).contains("Content-Range"));
    assert_eq!(srv.take_log().len(), 1);
    // Starting past the end: 416 is a client error, not retried.
    assert!(remote_err(s.read_range(1000, 10)).contains("416"));
    assert_eq!(srv.take_log().len(), 1);
}

#[test]
fn weak_etag_is_compared_but_not_sent() {
    let srv = Server::start(data(100), Some("W/\"w\""));
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    s.read_range(10, 10).unwrap();
    assert!(srv.take_log().iter().all(|(_, im)| im.is_none()));
    srv.set(|st| st.etag = Some("W/\"other\"".into()));
    assert!(remote_err(s.read_range(0, 10)).contains("changed"));
}

#[test]
fn bad_responses_fail_without_retry() {
    for fault in [
        Fault::IgnoreRange,
        Fault::WrongContentRange,
        Fault::ShortBody,
        Fault::LongBody,
        Fault::LongBodyNoLength,
        Fault::Status {
            status: 404,
            times: u32::MAX,
        },
        Fault::Status {
            status: 403,
            times: u32::MAX,
        },
    ] {
        let srv = Server::start(data(100), None);
        srv.set(|st| st.fault = fault);
        let s = srv.source();
        let why = remote_err(s.read_range(10, 20));
        assert_eq!(srv.take_log().len(), 1, "{fault:?}: {why}");
    }
}

#[test]
fn transient_errors_are_retried_at_most_twice() {
    for (status, times, ok) in [
        (500, 1, true),
        (503, 2, true),
        (429, 1, true),
        (500, u32::MAX, false),
    ] {
        let srv = Server::start(data(100), None);
        srv.set(|st| st.fault = Fault::Status { status, times });
        let r = srv.source().read_range(0, 10);
        assert_eq!(r.is_ok(), ok, "{status} x{times}: {r:?}");
        let expected = if ok { times as usize + 1 } else { 3 };
        assert_eq!(srv.take_log().len(), expected, "{status} x{times}");
    }
}

#[test]
fn stalled_response_times_out() {
    let srv = Server::start(data(100), None);
    srv.set(|st| st.fault = Fault::Stall);
    let t = Instant::now();
    remote_err(srv.source().read_range(0, 10));
    // Three 300 ms attempts plus 200 + 400 ms of backoff.
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    assert_eq!(srv.take_log().len(), 3);
}

#[test]
fn changed_object_is_detected() {
    // ETag changes and the server honours If-Match: 412, not retried.
    let srv = Server::start(data(100), Some("\"v1\""));
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| st.etag = Some("\"v2\"".into()));
    assert!(remote_err(s.read_range(0, 10)).contains("412"));
    assert_eq!(srv.take_log().len(), 2);

    // ETag changes and the server ignores If-Match: the response ETag gives it away.
    let srv = Server::start(data(100), Some("\"v1\""));
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| {
        st.etag = Some("\"v2\"".into());
        st.fault = Fault::IgnoreIfMatch;
    });
    assert!(remote_err(s.read_range(0, 10)).contains("changed"));

    // No ETag at all: only the total length can tell.
    let srv = Server::start(data(100), None);
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| st.data = data(101));
    assert!(remote_err(s.read_range(0, 10)).contains("changed"));
}

#[test]
fn bad_urls_are_rejected() {
    assert!(HttpSource::new("ftp://example.com/x").is_err());
    assert!(HttpSource::new("not a url").is_err());
}

#[test]
fn remote_archive_over_http() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let mut w = ArchiveWriter::create(
        &path,
        WriteOptions {
            block_size: 64,
            ..Default::default()
        },
    )
    .unwrap();
    let files: Vec<(String, Vec<u8>)> = (0..30)
        .map(|i| (format!("d{}/f{i:02}", i % 3), data(i * 5)))
        .collect();
    let mut sorted = files.clone();
    sorted.sort();
    for (p, d) in &sorted {
        w.add(p, &mut d.as_slice()).unwrap();
    }
    w.finish().unwrap();
    let srv = Server::start(std::fs::read(&path).unwrap(), Some("\"a\""));
    let a = Archive::open_remote(srv.source(), RemoteOptions::default()).unwrap();
    // Smaller than the first request, so that one request has the whole archive, and
    // nothing else is requested.
    assert_eq!(srv.take_log(), [(Some("bytes=0-65535".into()), None)]);
    assert_eq!(a.file_count().unwrap(), 30);
    for (p, d) in &files {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]), "{p}");
    }
    assert_eq!(a.read_dir("d1").unwrap().len(), 10);
    assert_eq!(srv.take_log(), []);
    // With the header only in the first request, blocks and data are fetched.
    let opts = RemoteOptions {
        open_prefix_bytes: 64,
        ..RemoteOptions::default()
    };
    let fetching = Archive::open_remote(srv.source(), opts).unwrap();
    for (p, d) in &files {
        assert_eq!(fetching.get(p).unwrap().as_deref(), Some(&d[..]), "{p}");
    }
    assert!(srv.take_log().len() > files.len());
    // An object whose length disagrees with its header is refused at open.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.push(0);
    let longer = Server::start(bytes, None);
    let err = Archive::open_remote(longer.source(), RemoteOptions::default())
        .err()
        .unwrap();
    assert!(err.to_string().contains("archive length"), "{err}");
    // Replacing the object mid-session is reported, not mixed in; the archive held
    // whole keeps answering from the version it read.
    srv.set(|st| st.etag = Some("\"b\"".into()));
    assert!(matches!(fetching.get("d2/f29"), Err(Error::Remote(_))));
    assert!(a.get("d2/f29").unwrap().is_some());
}

const PREFIX: u64 = 64 << 10;

#[test]
fn prefix_of_long_short_and_empty_objects() {
    // Longer than the prefix: exactly the prefix.
    let srv = Server::start(data(100_000), Some("\"v1\""));
    let s = srv.source();
    assert_eq!(
        s.read_prefix(PREFIX).unwrap(),
        data(100_000)[..PREFIX as usize]
    );
    assert_eq!(s.total_len(), Some(100_000));
    assert_eq!(srv.take_log(), [(Some("bytes=0-65535".into()), None)]);
    // The ETag of that first response is sent and enforced afterwards.
    assert_eq!(s.read_range(99_990, 10).unwrap(), data(100_000)[99_990..]);
    assert_eq!(srv.take_log()[0].1.as_deref(), Some("\"v1\""));
    srv.set(|st| st.etag = Some("\"v2\"".into()));
    assert!(remote_err(s.read_range(0, 10)).contains("412"));

    // Shorter than the prefix: the whole object, in one request.
    let srv = Server::start(data(1000), None);
    let s = srv.source();
    assert_eq!(s.read_prefix(PREFIX).unwrap(), data(1000));
    assert_eq!(s.total_len(), Some(1000));
    assert_eq!(srv.take_log().len(), 1);
    // Exactly the prefix length.
    let srv = Server::start(data(PREFIX as usize), None);
    assert_eq!(
        srv.source().read_prefix(PREFIX).unwrap().len(),
        PREFIX as usize
    );

    // Empty: the server answers 416, which is an empty prefix, not a retry; opening
    // it fails cleanly as a truncated archive.
    let srv = Server::start(Vec::new(), None);
    assert_eq!(srv.source().read_prefix(PREFIX).unwrap(), Vec::<u8>::new());
    assert_eq!(srv.take_log().len(), 1);
    let err = Archive::open_remote(srv.source(), RemoteOptions::default())
        .err()
        .unwrap();
    assert!(
        matches!(err, Error::Format(corfs::FormatError::Truncated)),
        "{err:?}"
    );
    assert_eq!(srv.take_log().len(), 1);
    // A 416 for a non-empty object (here: past the end) is still an error.
    let srv = Server::start(data(10), None);
    assert!(remote_err(srv.source().read_range(10, 1)).contains("416"));
}

#[test]
fn bad_prefix_responses_fail_without_retry() {
    for len in [1000, 100_000] {
        for fault in [
            Fault::IgnoreRange,
            Fault::WrongContentRange,
            Fault::CutRange,
            Fault::ShortBody,
            Fault::LongBody,
            Fault::LongBodyNoLength,
            Fault::Status {
                status: 404,
                times: u32::MAX,
            },
        ] {
            let srv = Server::start(data(len), None);
            srv.set(|st| st.fault = fault);
            let why = remote_err(srv.source().read_prefix(PREFIX));
            assert_eq!(srv.take_log().len(), 1, "{len} {fault:?}: {why}");
        }
    }
}

#[test]
fn transient_prefix_errors_are_retried() {
    for (status, times, ok) in [(503, 2, true), (429, 1, true), (500, u32::MAX, false)] {
        let srv = Server::start(data(1000), None);
        srv.set(|st| st.fault = Fault::Status { status, times });
        let r = srv.source().read_prefix(PREFIX);
        assert_eq!(r.is_ok(), ok, "{status} x{times}: {r:?}");
        let expected = if ok { times as usize + 1 } else { 3 };
        assert_eq!(srv.take_log().len(), expected, "{status} x{times}");
    }
}

// ---- Connections ------------------------------------------------------------------------
//
// The server above closes every connection, so it cannot show whether one is reused.
// This one keeps them open (HTTP/1.1 persistent connections, as object stores and CDNs
// do) and counts the connections it accepts.

struct KeepAlive {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
}

impl KeepAlive {
    /// Serves the files directly below `root`: a ranged GET with 206, a plain GET (or,
    /// with `ignore_range`, every GET) with 200 and the whole file.
    fn start(root: PathBuf) -> KeepAlive {
        Self::start_with(root, false)
    }

    fn start_with(root: PathBuf, ignore_range: bool) -> KeepAlive {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let root = Arc::new(root);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let root = root.clone();
                std::thread::spawn(move || serve_persistent(stream, &root, ignore_range));
            }
        });
        KeepAlive { addr, connections }
    }

    fn url(&self, name: &str) -> String {
        format!("http://{}/{name}", self.addr)
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// Answers requests on one connection until the client closes it.
fn serve_persistent(stream: TcpStream, root: &Path, ignore_range: bool) {
    let mut r = BufReader::new(stream.try_clone().unwrap());
    let mut w = stream;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
        let mut range = None;
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            match l.split_once(':') {
                Some((k, v)) if k.eq_ignore_ascii_case("range") => {
                    range = Some(v.trim().to_owned())
                }
                _ => {}
            }
        }
        let name = target.trim_start_matches('/');
        let Ok(data) = std::fs::read(root.join(name)) else {
            let _ = w.write_all(b"HTTP/1.1 404 X\r\nContent-Length: 0\r\n\r\n");
            continue;
        };
        if ignore_range || range.is_none() {
            let head = format!("HTTP/1.1 200 X\r\nContent-Length: {}\r\n\r\n", data.len());
            if w.write_all(head.as_bytes()).is_err() || w.write_all(&data).is_err() {
                return;
            }
            continue;
        }
        let parsed = range.as_deref().and_then(|r| {
            let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
        });
        let (head, body) = match parsed.filter(|&(a, b)| a <= b && a < data.len()) {
            Some((a, b)) => {
                let b = b.min(data.len() - 1);
                let head = format!(
                    "HTTP/1.1 206 X\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\n\r\n",
                    data.len(),
                    b - a + 1
                );
                (head, &data[a..=b])
            }
            None => (
                "HTTP/1.1 404 X\r\nContent-Length: 0\r\n\r\n".to_owned(),
                &[][..],
            ),
        };
        if w.write_all(head.as_bytes()).is_err() || w.write_all(body).is_err() {
            return;
        }
    }
}

#[test]
fn sources_reuse_connections() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("x.bin"), data(10_000)).unwrap();
    let srv = KeepAlive::start(tmp.path().to_owned());
    let s = HttpSource::new(&srv.url("x.bin")).unwrap();
    for i in 0..20 {
        assert_eq!(
            s.read_range(i * 100, 100).unwrap(),
            data(10_000)[i as usize * 100..][..100]
        );
    }
    let one = srv.connections();
    // Another source for an object on the same server, and one made after both are gone.
    let t = HttpSource::new(&srv.url("x.bin")).unwrap();
    t.read_range(0, 10).unwrap();
    drop((s, t));
    HttpSource::new(&srv.url("x.bin"))
        .unwrap()
        .read_range(0, 10)
        .unwrap();
    assert_eq!((one, srv.connections()), (1, 1));
}

#[test]
fn concurrent_reads_keep_their_connections() {
    const THREADS: usize = 8;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("x.bin"), data(10_000)).unwrap();
    let srv = KeepAlive::start(tmp.path().to_owned());
    let s = Arc::new(HttpSource::new(&srv.url("x.bin")).unwrap());
    let barrier = Arc::new(Barrier::new(THREADS));
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let (s, barrier) = (s.clone(), barrier.clone());
            std::thread::spawn(move || {
                // All threads ask at once, round after round, as a map view asking for
                // the tiles it shows does.
                for i in 0..20 {
                    barrier.wait();
                    s.read_range(i * 100, 100).unwrap();
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    assert!(srv.connections() <= THREADS, "{}", srv.connections());
}

#[test]
fn a_collection_by_url_shares_connections() {
    const ARCHIVES: usize = 6;
    let tmp = tempfile::tempdir().unwrap();
    let mut rows = Vec::new();
    for i in 0..ARCHIVES {
        let path = tmp.path().join(format!("a{i}.corfs"));
        let mut w = ArchiveWriter::create(&path, WriteOptions::default()).unwrap();
        w.add(&format!("a{i}/f"), &mut format!("{i}").as_bytes())
            .unwrap();
        w.finish().unwrap();
        let h = *Archive::open_mapped(&path).unwrap().header().unwrap();
        rows.push(format!(
            r#"{{"path": "a{i}", "archive": "a{i}.corfs", "size": {}, "root_crc32c": {}}}"#,
            h.archive_length, h.root.crc32c
        ));
    }
    let manifest = format!(
        r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [{}]}}"#,
        rows.join(", ")
    );
    std::fs::write(tmp.path().join("m.corfs.json"), manifest).unwrap();
    let srv = KeepAlive::start(tmp.path().to_owned());
    let a = Archive::open_collection_url(&srv.url("m.corfs.json")).unwrap();
    for i in 0..ARCHIVES {
        let got = a.get(&format!("a{i}/f")).unwrap().map(|c| c.into_owned());
        assert_eq!(got, Some(format!("{i}").into_bytes()));
    }
    assert_eq!(srv.connections(), 1);
}

// ---- Manifests by plain GET ---------------------------------------------------------------

/// A manifest is read whole by a plain GET, so a server answering 200 serves it, while
/// each archive still needs proper 206 responses.
#[test]
fn a_manifest_is_fetched_whole_but_archives_need_ranges() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("a.corfs");
    let mut w = ArchiveWriter::create(&path, WriteOptions::default()).unwrap();
    w.add("a/f", &mut &b"x"[..]).unwrap();
    w.finish().unwrap();
    let h = *Archive::open_mapped(&path).unwrap().header().unwrap();
    let manifest = format!(
        r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [{{"path": "a", "archive": "a.corfs", "size": {}, "root_crc32c": {}}}]}}"#,
        h.archive_length, h.root.crc32c
    );
    std::fs::write(tmp.path().join("m.corfs.json"), manifest).unwrap();

    let srv = KeepAlive::start(tmp.path().to_owned());
    let a = Archive::open_collection_url(&srv.url("m.corfs.json")).unwrap();
    assert_eq!(a.get("a/f").unwrap().as_deref(), Some(&b"x"[..]));

    // A server that ignores Range everywhere: the manifest opens, the archive does not.
    let srv = KeepAlive::start_with(tmp.path().to_owned(), true);
    let a = Archive::open_collection_url(&srv.url("m.corfs.json")).unwrap();
    match a.get("a/f") {
        Err(Error::Remote(why)) => assert!(why.contains("HTTP 200"), "{why}"),
        other => panic!("expected Error::Remote, got {other:?}"),
    }
    assert!(Archive::open_collection_url(&srv.url("none.json")).is_err());
}

#[test]
fn a_manifest_over_the_limit_is_refused() {
    use corfs::collection::MAX_MANIFEST_LEN;
    // Valid JSON up to its size, so only the size can be the reason.
    let mut big = b"{\"format\": \"corfs-collection\"".to_vec();
    big.resize(MAX_MANIFEST_LEN as usize, b' ');
    big.push(b'}');
    let srv = Server::start(big, None);
    let err = Archive::open_collection_url(&srv.url()).err().unwrap();
    assert!(
        matches!(&err, Error::Collection(s) if s.contains("16 MiB")),
        "{err:?}"
    );
    assert_eq!(srv.take_log(), [(None, None)], "one plain GET");
    // `get_all` cuts the body at its limit, and retries as range reads do.
    let srv = Server::start(data(100), None);
    assert_eq!(srv.source().get_all(10).unwrap(), data(100)[..10]);
    srv.set(|st| {
        st.fault = Fault::Status {
            status: 503,
            times: 1,
        }
    });
    assert_eq!(srv.source().get_all(1000).unwrap(), data(100));
    srv.set(|st| {
        st.fault = Fault::Status {
            status: 404,
            times: u32::MAX,
        }
    });
    srv.take_log();
    assert!(remote_err(srv.source().get_all(1000)).contains("404"));
    assert_eq!(srv.take_log().len(), 1, "404 is not retried");
}
