//! A tiny HTTP/1.1 server with `Range` support over one local file, for the tests and
//! the self-test of remote archives (no network, no dependency). One request per
//! connection (`Connection: close`) keeps it trivial. It binds to 127.0.0.1 only and
//! exists only while a test or the self-test holds it; the app never starts one.
//! It is compiled into the app only for the self-test (`CORFS_VIEWER_SELF_TEST`, about
//! ten requests); the app's own remote reads go to the archive's server through
//! `corfs::remote::HttpSource`, which reuses connections.
//!
//! What is served depends on the URL path, so a test picks a behaviour by URL:
//! - `/<file name>`: the file, `206` for `Range: bytes=a-b` (clamped to the end, `416`
//!   past it), `200` without a Range.
//! - `/norange/<file name>`: always `200` with the whole file (a server that ignores
//!   Range).
//! - `/stall/<file name>`: never answers (holds the connection for a while).
//! - `/<relative path>` of another file in the same directory, served as the file is
//!   (for a collection's manifest and its archives); no `..` or empty components.
//! - anything else: `404`.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub struct Server {
    addr: SocketAddr,
    requests: Arc<AtomicU64>,
}

impl Server {
    /// Serves `file` from a background thread until the process ends.
    #[cfg(test)]
    pub fn start(file: PathBuf) -> Server {
        Self::try_start(file).expect("bind 127.0.0.1")
    }

    pub fn try_start(file: PathBuf) -> std::io::Result<Server> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(AtomicU64::new(0));
        let count = requests.clone();
        let file = Arc::new(file);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (file, count) = (file.clone(), count.clone());
                std::thread::spawn(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    let _ = handle(stream, &file);
                });
            }
        });
        Ok(Server { addr, requests })
    }

    /// `http://127.0.0.1:<port>/<rel>`, `rel` percent-encoded except for `/`.
    pub fn url(&self, rel: &str) -> String {
        const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
            .remove(b'/')
            .remove(b'.')
            .remove(b'-')
            .remove(b'_');
        let rel = percent_encoding::utf8_percent_encode(rel, SET);
        format!("http://{}/{rel}", self.addr)
    }

    /// Requests received so far (the server's own count, to check the app's).
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }
}

fn handle(stream: TcpStream, file: &Path) -> std::io::Result<()> {
    let mut r = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut range = None;
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':')
            && k.eq_ignore_ascii_case("range")
        {
            range = Some(v.trim().to_owned());
        }
    }
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The query is not part of the name (a presigned URL's signature, in the tests).
    let raw = target.split('?').next().unwrap_or_default();
    // Names with spaces or non-ASCII characters arrive percent-encoded.
    let path = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
    let mut w = stream;
    let dir = file.parent().unwrap_or(Path::new(""));
    let sibling = |p: &str| {
        // No `..` or empty components: nothing outside the directory is served.
        let ok = !p.split('/').any(|c| c.is_empty() || c == "." || c == "..");
        Some(dir.join(p)).filter(|f| ok && f.is_file())
    };
    let (mode, served) = match path.strip_prefix('/') {
        Some(p) if p == name => ("plain", file.to_path_buf()),
        Some(p) if p == format!("norange/{name}") => ("norange", file.to_path_buf()),
        Some(p) if p == format!("stall/{name}") => ("stall", file.to_path_buf()),
        Some(p) => match sibling(p) {
            Some(f) => ("plain", f),
            None => return reply(&mut w, 404, &[], &[]),
        },
        None => return reply(&mut w, 404, &[], &[]),
    };
    if mode == "stall" {
        std::thread::sleep(Duration::from_secs(10));
        return Ok(());
    }
    let mut f = std::fs::File::open(served)?;
    let len = f.metadata()?.len();
    let range = range
        .filter(|_| mode == "plain")
        .and_then(|v| parse(&v, len));
    match range {
        Some(Ok((a, b))) => {
            let mut body = vec![0u8; (b - a + 1) as usize];
            f.seek(SeekFrom::Start(a))?;
            f.read_exact(&mut body)?;
            let cr = format!("bytes {a}-{b}/{len}");
            reply(&mut w, 206, &[("Content-Range", &cr)], &body)
        }
        Some(Err(())) => {
            let cr = format!("bytes */{len}");
            reply(&mut w, 416, &[("Content-Range", &cr)], &[])
        }
        None => {
            let mut body = Vec::new();
            f.read_to_end(&mut body)?;
            reply(&mut w, 200, &[], &body)
        }
    }
}

/// `bytes=a-b` or `bytes=a-` → inclusive range clamped to the file; `Err` when it starts
/// past the end; `None` for anything else (then ignored, as RFC 9110 allows).
fn parse(v: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
    let a: u64 = a.parse().ok()?;
    let b: u64 = if b.is_empty() {
        u64::MAX
    } else {
        b.parse().ok()?
    };
    if b < a {
        return None;
    }
    if a >= len {
        return Some(Err(()));
    }
    Some(Ok((a, b.min(len - 1))))
}

fn reply(
    w: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.write_all(body)
}
