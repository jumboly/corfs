//! `HttpSource` against a tiny local HTTP/1.1 server with switchable faults.
#![cfg(feature = "http")]

mod common;

use common::Capped;
use corfs::remote::{HttpSource, RangeSource, RemoteErrorKind, RemoteOptions};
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
    /// Send all but the last byte of the body, then nothing.
    StallBody,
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
    let (stall_body, (status, headers, mut body)) = {
        let mut st = state.lock().unwrap();
        st.log.push((range.clone(), if_match.clone()));
        let stall_body = st.fault == Fault::StallBody;
        (stall_body, respond(&mut st, range, if_match))
    };
    if stall_body {
        body.pop();
    }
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
    if stall_body {
        std::thread::sleep(Duration::from_secs(5));
    }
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

/// The message of a remote error, which must be of the given kind.
fn remote_err(r: corfs::Result<Vec<u8>>, expected: RemoteErrorKind) -> String {
    match r {
        Err(Error::Remote { kind, message }) => {
            assert_eq!(kind, expected, "{message}");
            message
        }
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
    assert!(remote_err(s.read_range(995, 10), RemoteErrorKind::Other).contains("Content-Range"));
    assert_eq!(srv.take_log().len(), 1);
    // Starting past the end: 416 is a client error, not retried.
    assert!(remote_err(s.read_range(1000, 10), RemoteErrorKind::Other).contains("416"));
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
    assert!(remote_err(s.read_range(0, 10), RemoteErrorKind::Changed).contains("changed"));
}

#[test]
fn bad_responses_fail_without_retry() {
    let status = |status| Fault::Status {
        status,
        times: u32::MAX,
    };
    for (fault, kind) in [
        (Fault::IgnoreRange, RemoteErrorKind::NoRange),
        (Fault::WrongContentRange, RemoteErrorKind::Other),
        (Fault::ShortBody, RemoteErrorKind::Other),
        (Fault::LongBody, RemoteErrorKind::Other),
        (Fault::LongBodyNoLength, RemoteErrorKind::Other),
        (status(404), RemoteErrorKind::NotFound),
        (status(410), RemoteErrorKind::NotFound),
        (status(401), RemoteErrorKind::Denied),
        (status(403), RemoteErrorKind::Denied),
        (status(400), RemoteErrorKind::Other),
    ] {
        let srv = Server::start(data(100), None);
        srv.set(|st| st.fault = fault);
        let s = srv.source();
        let why = remote_err(s.read_range(10, 20), kind);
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
        if !ok {
            remote_err(r, RemoteErrorKind::Other);
        }
        let expected = if ok { times as usize + 1 } else { 3 };
        assert_eq!(srv.take_log().len(), expected, "{status} x{times}");
    }
}

#[test]
fn stalled_response_times_out() {
    // In the body, ureq hands the timeout over inside an `io::Error`.
    for fault in [Fault::Stall, Fault::StallBody] {
        let srv = Server::start(data(100), None);
        srv.set(|st| st.fault = fault);
        let t = Instant::now();
        remote_err(srv.source().read_range(0, 10), RemoteErrorKind::Timeout);
        // Three 300 ms attempts plus 200 + 400 ms of backoff.
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        assert_eq!(srv.take_log().len(), 3, "{fault:?}");
    }
}

// The next two use the default timeouts: Windows takes about 2 s to report a refused
// connection, which a short one would turn into a timeout.

#[test]
fn refused_connection_is_unreachable() {
    // A port nothing listens on: bind one, then let it go.
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let s = HttpSource::new(&format!("http://{addr}/x.corfs")).unwrap();
    remote_err(s.read_range(0, 10), RemoteErrorKind::Unreachable);
}

#[test]
fn unresolvable_host_is_unreachable() {
    // DNS labels have at most 63 bytes, so the resolver refuses this one without asking
    // a server.
    let url = format!("http://{}.invalid/x.corfs", "a".repeat(64));
    let s = HttpSource::new(&url).unwrap();
    remote_err(s.read_range(0, 10), RemoteErrorKind::Unreachable);
}

#[test]
fn connection_lost_after_connecting_is_not_unreachable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // The request is read first: closing at once could fail the client's setup of
            // the socket instead of its wait for the answer.
            let lines = BufReader::new(stream).lines().map_while(|l| l.ok());
            lines.take_while(|l| !l.is_empty()).for_each(drop);
        }
    });
    let s = HttpSource::new(&format!("http://{addr}/x.corfs")).unwrap();
    remote_err(s.read_range(0, 10), RemoteErrorKind::Other);
}

#[test]
fn changed_object_is_detected() {
    // ETag changes and the server honours If-Match: 412, not retried.
    let srv = Server::start(data(100), Some("\"v1\""));
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| st.etag = Some("\"v2\"".into()));
    assert!(remote_err(s.read_range(0, 10), RemoteErrorKind::Changed).contains("412"));
    assert_eq!(srv.take_log().len(), 2);

    // ETag changes and the server ignores If-Match: the response ETag gives it away.
    let srv = Server::start(data(100), Some("\"v1\""));
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| {
        st.etag = Some("\"v2\"".into());
        st.fault = Fault::IgnoreIfMatch;
    });
    assert!(remote_err(s.read_range(0, 10), RemoteErrorKind::Changed).contains("changed"));

    // No ETag at all: only the total length can tell.
    let srv = Server::start(data(100), None);
    let s = srv.source();
    s.read_range(0, 10).unwrap();
    srv.set(|st| st.data = data(101));
    assert!(remote_err(s.read_range(0, 10), RemoteErrorKind::Changed).contains("changed"));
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
    assert_eq!(a.file_count(), 30);
    for (p, d) in &files {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]), "{p}");
    }
    assert_eq!(a.read_dir("d1").unwrap().len(), 10);
    assert_eq!(srv.take_log(), []);
    // With the header only in the first request, blocks and data are fetched.
    let len = std::fs::metadata(&path).unwrap().len();
    let fetching = Archive::open_remote(
        Capped::header_only(srv.source(), len),
        RemoteOptions::default(),
    )
    .unwrap();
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
    assert!(matches!(
        fetching.get("d2/f29"),
        Err(Error::Remote {
            kind: RemoteErrorKind::Changed,
            ..
        })
    ));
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
    assert!(remote_err(s.read_range(0, 10), RemoteErrorKind::Changed).contains("412"));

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
    assert!(remote_err(srv.source().read_range(10, 1), RemoteErrorKind::Other).contains("416"));
}

#[test]
fn bad_prefix_responses_fail_without_retry() {
    for len in [1000, 100_000] {
        let missing = Fault::Status {
            status: 404,
            times: u32::MAX,
        };
        for (fault, kind) in [
            (Fault::IgnoreRange, RemoteErrorKind::NoRange),
            (Fault::WrongContentRange, RemoteErrorKind::Other),
            (Fault::CutRange, RemoteErrorKind::Other),
            (Fault::ShortBody, RemoteErrorKind::Other),
            (Fault::LongBody, RemoteErrorKind::Other),
            (Fault::LongBodyNoLength, RemoteErrorKind::Other),
            (missing, RemoteErrorKind::NotFound),
        ] {
            let srv = Server::start(data(len), None);
            srv.set(|st| st.fault = fault);
            let why = remote_err(srv.source().read_prefix(PREFIX), kind);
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
        if !ok {
            remote_err(r, RemoteErrorKind::Other);
        }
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
    /// Serves the files directly below `root` to ranged GETs, with 206.
    fn start(root: PathBuf) -> KeepAlive {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let root = Arc::new(root);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let root = root.clone();
                std::thread::spawn(move || serve_persistent(stream, &root));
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
fn serve_persistent(stream: TcpStream, root: &Path) {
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
