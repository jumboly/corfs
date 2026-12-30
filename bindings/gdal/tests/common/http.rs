//! A minimal HTTP/1.1 file server with Range support, for counting what GDAL's
//! `/vsicurl/` sends (std::net only; localhost; no network access needed).
//!
//! Serves the files under a root directory, read from disk on every request so a
//! test can replace a file between requests. Directories are 404: a "dumb" server
//! without listings, which is the common case for object stores behind plain HTTP.
//! Every request is logged (method, path, Range, status, body bytes sent).
//! Optionally it requires HTTP basic authentication, or redirects a path prefix
//! (`302`), as hosting and CDNs commonly do.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Req {
    pub method: String,
    /// Request target as sent (with any query string).
    pub path: String,
    pub range: Option<String>,
    /// The `Authorization` header, if sent.
    pub auth: Option<String>,
    pub status: u16,
    /// Body bytes of the answer.
    pub sent: u64,
}

/// Misbehaviours a test can switch on (applies to every following request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Answer every request with this status and an empty body.
    Status(u16),
    /// Ignore `Range` and send `200` with the whole file.
    IgnoreRange,
    /// Announce the full length of the answer, send half of it, then close.
    Truncate,
}

struct Shared {
    root: PathBuf,
    log: Mutex<Vec<Req>>,
    fault: Mutex<Fault>,
    /// Expected `Authorization` header value; requests without it get `401`.
    auth: Mutex<Option<String>>,
    /// (from, to) path prefixes: a request under `from` is answered `302` to `to`.
    redirect: Mutex<Option<(String, String)>>,
    stop: AtomicBool,
}

pub struct Server {
    shared: Arc<Shared>,
    pub port: u16,
}

impl Server {
    pub fn start(root: &Path) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            root: root.to_owned(),
            log: Mutex::new(Vec::new()),
            fault: Mutex::new(Fault::None),
            auth: Mutex::new(None),
            redirect: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let s = Arc::clone(&shared);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if s.stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let s = Arc::clone(&s);
                std::thread::spawn(move || {
                    let _ = serve(&s, conn);
                });
            }
        });
        Server { shared, port }
    }

    /// `http://127.0.0.1:<port>/<rel>`
    pub fn url(&self, rel: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.port,
            rel.trim_start_matches('/')
        )
    }

    pub fn take_log(&self) -> Vec<Req> {
        std::mem::take(&mut *self.shared.log.lock().unwrap())
    }

    pub fn set_fault(&self, f: Fault) {
        *self.shared.fault.lock().unwrap() = f;
    }

    /// Requires HTTP basic authentication with these credentials from now on.
    pub fn require_basic_auth(&self, user: &str, password: &str) {
        let token = base64(format!("{user}:{password}").as_bytes());
        *self.shared.auth.lock().unwrap() = Some(format!("Basic {token}"));
    }

    /// Answers requests whose path starts with `from` with `302 Found` to the same path
    /// with `from` replaced by `to` (query string kept).
    pub fn redirect(&self, from: &str, to: &str) {
        *self.shared.redirect.lock().unwrap() = Some((from.into(), to.into()));
    }
}

/// RFC 4648 base64 with padding (for the basic-auth header).
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so its thread ends.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Requests and body bytes of a log.
pub fn totals(log: &[Req]) -> (usize, u64) {
    (log.len(), log.iter().map(|r| r.sent).sum())
}

/// One keep-alive connection: requests are answered in order until the client closes.
fn serve(s: &Shared, conn: TcpStream) -> std::io::Result<()> {
    let mut out = conn.try_clone()?;
    let mut rd = BufReader::new(conn);
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Ok(());
        };
        let (method, target) = (method.to_owned(), target.to_owned());
        let mut range = None;
        let mut auth = None;
        let mut close = false;
        loop {
            let mut h = String::new();
            if rd.read_line(&mut h)? == 0 {
                return Ok(());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let v = v.trim();
                if k.eq_ignore_ascii_case("range") {
                    range = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("authorization") {
                    auth = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close") {
                    close = true;
                }
            }
        }
        let fault = *s.fault.lock().unwrap();
        let expected = s.auth.lock().unwrap().clone();
        let redirect = s.redirect.lock().unwrap().clone();
        // Built in memory and logged before it is sent: a client that has the whole answer
        // may read the log at once.
        let mut answer = Vec::new();
        let (status, sent, keep) = if expected.is_some() && auth != expected {
            write!(
                answer,
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"corfs\"\r\nContent-Length: 0\r\n\r\n"
            )?;
            (401, 0, true)
        } else if let Some(to) = redirect
            .as_ref()
            .and_then(|(from, to)| Some(format!("{to}{}", target.strip_prefix(from.as_str())?)))
        {
            write!(
                answer,
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
            )?;
            (302, 0, true)
        } else {
            respond(s, &mut answer, &method, &target, range.as_deref(), fault)?
        };
        s.log.lock().unwrap().push(Req {
            method,
            path: target,
            range,
            auth,
            status,
            sent,
        });
        out.write_all(&answer)?;
        if close || !keep {
            let _ = out.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
    }
}

/// Writes one response to `out`; returns (status, body bytes, keep the connection).
fn respond(
    s: &Shared,
    out: &mut Vec<u8>,
    method: &str,
    target: &str,
    range: Option<&str>,
    fault: Fault,
) -> std::io::Result<(u16, u64, bool)> {
    if let Fault::Status(code) = fault {
        write!(out, "HTTP/1.1 {code} Fault\r\nContent-Length: 0\r\n\r\n")?;
        return Ok((code, 0, true));
    }
    let path = target.split('?').next().unwrap_or_default();
    let file = s.root.join(path.trim_start_matches('/'));
    let data = match std::fs::metadata(&file) {
        Ok(m) if m.is_file() => std::fs::read(&file)?,
        _ => {
            write!(out, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            return Ok((404, 0, true));
        }
    };
    let total = data.len() as u64;
    let head = method == "HEAD";
    let wanted = match (range, fault) {
        (Some(r), f) if f != Fault::IgnoreRange => match parse_range(r, total) {
            Some(x) => Some(x),
            None => {
                write!(
                    out,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n\r\n"
                )?;
                return Ok((416, 0, true));
            }
        },
        _ => None,
    };
    let (status, body, extra) = match wanted {
        Some((a, b)) => (
            206,
            &data[a as usize..=b as usize],
            format!("Content-Range: bytes {a}-{b}/{total}\r\n"),
        ),
        None => (200, &data[..], String::new()),
    };
    write!(
        out,
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{extra}\r\n",
        if status == 200 {
            "OK"
        } else {
            "Partial Content"
        },
        body.len()
    )?;
    if head {
        return Ok((status, 0, true));
    }
    if fault == Fault::Truncate {
        let half = &body[..body.len() / 2];
        out.write_all(half)?;
        return Ok((status, half.len() as u64, false));
    }
    out.write_all(body)?;
    Ok((status, body.len() as u64, true))
}

/// A single `bytes=` range as inclusive (first, last), clamped to the file; `None` if
/// unsatisfiable or a form this server does not support (several ranges).
fn parse_range(r: &str, total: u64) -> Option<(u64, u64)> {
    let spec = r.strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (first, last) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (total.saturating_sub(n), total - 1)
    } else {
        let first: u64 = a.parse().ok()?;
        let last = if b.is_empty() {
            total - 1
        } else {
            b.parse::<u64>().ok()?.min(total - 1)
        };
        (first, last)
    };
    (first <= last && first < total).then_some((first, last))
}
