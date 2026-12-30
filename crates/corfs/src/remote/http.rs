use super::{RangeSource, RemoteErrorKind};
use crate::{Error, Result};
use std::io::{ErrorKind, Read};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;
use ureq::http::{Response, Uri};
use ureq::tls::{TlsConfig, TlsProvider};

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const RETRIES: u32 = 2;
const BACKOFF: Duration = Duration::from_millis(200);

/// A [`RangeSource`] over one HTTP(S) URL using `Range: bytes=a-b` requests.
///
/// Every response must be `206 Partial Content` with a `Content-Range` that matches
/// the request exactly (for [`read_prefix`](RangeSource::read_prefix): up to the end of
/// a shorter object) and a body of exactly that length. An empty object answers a
/// prefix request with 416, which yields an empty prefix.
///
/// **Version identity:** the `ETag` (if any) and total length of the first response
/// are remembered; every later response must repeat them, and later requests send
/// `If-Match` with a strong `ETag`, so an object replaced on the server is reported
/// as "archive changed" instead of mixing bytes of two versions. If the server sends
/// no `ETag`, only the total-length check and the format's CRC chain (header → root
/// → blocks → file data in [`Archive::get`](crate::Archive::get)) protect
/// against that; a same-length replacement is then caught only where a CRC is checked.
///
/// Transport errors, 5xx and 429 are retried at most twice with a short backoff;
/// anything else, including a validation failure, fails at once.
///
/// All sources in the process share one connection pool, so connections are kept open
/// and reused across requests, across archives and across sources made and dropped (an idle connection is closed after 15 s).
pub struct HttpSource {
    url: Uri,
    connect: Duration,
    request: Duration,
    object: Object,
}

/// Idle connections kept per host and in all. A connection beyond these is closed after
/// its request, so the next request opens a new one: with more requests in flight than
/// kept (ureq keeps 3 per host by default), every round of them would open new
/// connections, and each closed one holds a local port for minutes (TIME_WAIT), which
/// can run out (Windows has about 16,000). 16 covers a map view asking for its tiles at
/// once; 32 in all keeps the idle sockets few next to a process's descriptor limit.
const IDLE_PER_HOST: usize = 16;
const IDLE_TOTAL: usize = 32;

/// The agent every source uses. One per source would give each its own pool: every
/// archive opened would open a connection (and a TLS handshake) of its own, and keep
/// idle ones per archive.
pub(super) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        // ring keeps the build small (ureq's default, aws-lc-rs, is a large C/cmake
        // build). rustls deprecated it only because it lacks post-quantum key exchange.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        ureq::Agent::config_builder()
            // Statuses are classified below (retry or not), so they must not become errors.
            .http_status_as_error(false)
            .max_idle_connections_per_host(IDLE_PER_HOST)
            .max_idle_connections(IDLE_TOTAL)
            .tls_config(tls)
            .build()
            .new_agent()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    etag: Option<String>,
    total: u64,
}

/// A failed attempt: whether another one may help, its kind and the message.
pub(super) enum Failure {
    Transient(RemoteErrorKind, String),
    Fatal(RemoteErrorKind, String),
}

/// The kind of a failure below HTTP.
fn transport_kind(e: &ureq::Error) -> RemoteErrorKind {
    match e {
        ureq::Error::Timeout(_) => RemoteErrorKind::Timeout,
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => RemoteErrorKind::Unreachable,
        // The kinds that need a connection are listed, and the rest is taken for a failure
        // to connect, not the other way round: std reports a name that does not resolve
        // with a kind that stable code cannot name, and the text is the system's, in its
        // language. `InvalidData` is how rustls reports a TLS failure (a bad certificate).
        ureq::Error::Io(e) => match e.kind() {
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
            | ErrorKind::InvalidData => RemoteErrorKind::Other,
            _ => RemoteErrorKind::Unreachable,
        },
        _ => RemoteErrorKind::Other,
    }
}

/// The failure that a status means by itself.
pub(super) fn status_failure(status: u16, message: String) -> Failure {
    match status {
        429 | 500..=599 => Failure::Transient(RemoteErrorKind::Other, message),
        404 | 410 => Failure::Fatal(RemoteErrorKind::NotFound, message),
        401 | 403 => Failure::Fatal(RemoteErrorKind::Denied, message),
        _ => Failure::Fatal(RemoteErrorKind::Other, message),
    }
}

/// A request that got no response.
pub(super) fn call_failure(e: ureq::Error) -> Failure {
    Failure::Transient(transport_kind(&e), e.to_string())
}

/// A failure while receiving the body, which ureq hands over as an `io::Error` with its
/// own error (a timeout) inside. The message is that of the `io::Error`.
fn body_failure(e: std::io::Error) -> Failure {
    let message = e.to_string();
    Failure::Transient(transport_kind(&ureq::Error::from(e)), message)
}

impl HttpSource {
    pub fn new(url: &str) -> Result<HttpSource> {
        Self::with_timeouts(url, CONNECT_TIMEOUT, REQUEST_TIMEOUT)
    }

    /// For tests only: the timeouts are fixed constants otherwise.
    #[doc(hidden)]
    pub fn with_timeouts(url: &str, connect: Duration, request: Duration) -> Result<HttpSource> {
        let bad = |why: &str| Error::InvalidInput(format!("{url}: {why}"));
        let uri: Uri = url.parse().map_err(|_| bad("not a valid URL"))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) {
            return Err(bad("only http:// and https:// URLs are supported"));
        }
        Ok(HttpSource {
            url: uri,
            connect,
            request,
            object: Object::default(),
        })
    }

    fn send(&self, headers: Headers) -> Attempt<Response<ureq::Body>> {
        // The timeouts are this source's, set per request on the shared agent.
        let mut req = agent()
            .get(self.url.clone())
            .config()
            .timeout_connect(Some(self.connect))
            .timeout_global(Some(self.request))
            .build();
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.call().map_err(call_failure)
    }
}

impl RangeSource for HttpSource {
    /// Known after the first response (its `Content-Range` total).
    fn total_len(&self) -> Option<u64> {
        self.object.total_len()
    }

    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.object.read_range(offset, len, &|h| self.send(h))
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.object.read_prefix(max_len, &|h| self.send(h))
    }
}

/// The headers that a request must carry, as (name, value).
pub(super) type Headers<'a> = &'a [(&'static str, &'a str)];
pub(super) type Attempt<T> = std::result::Result<T, Failure>;
/// Makes one GET with the given headers.
pub(super) type SendFn<'a> = &'a dyn Fn(Headers) -> Attempt<Response<ureq::Body>>;

/// The object that a source reads: the checks that every response must pass, and the
/// version they hold it to. How a request is made is the source's: `send` makes one GET
/// with the given headers.
#[derive(Default)]
pub(super) struct Object {
    seen: Mutex<Option<Version>>,
}

impl Object {
    /// One request for `bytes=offset-last`. With `prefix` (only at offset 0) the server
    /// may answer a shorter range ending at the object's end, as RFC 9110 prescribes.
    fn attempt(&self, offset: u64, last: u64, prefix: bool, send: SendFn) -> Attempt<Vec<u8>> {
        use Failure::Fatal;
        use RemoteErrorKind::{Changed, NoRange, Other};
        let known = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let range = format!("bytes={offset}-{last}");
        let mut headers = vec![("range", range.as_str())];
        // If-Match uses strong comparison, so a weak tag would always fail with 412;
        // weak tags are still compared on the response below.
        if let Some(tag) = known
            .as_ref()
            .and_then(|v| v.etag.as_deref())
            .filter(|t| !t.starts_with("W/"))
        {
            headers.push(("if-match", tag));
        }
        let resp = send(&headers)?;
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        match status {
            206 => {}
            // Even `bytes=0-` is unsatisfiable for an empty object; its prefix is empty
            // (and the caller then finds no header). Any other 416 is a plain failure.
            416 if prefix && header("content-range").and_then(unsatisfied_total) == Some(0) => {
                return Ok(Vec::new());
            }
            412 => return Err(Fatal(Changed, "archive changed on the server (412)".into())),
            200 => {
                return Err(Fatal(
                    NoRange,
                    "server ignored the Range request (HTTP 200)".into(),
                ));
            }
            _ => return Err(status_failure(status, format!("HTTP {status}"))),
        }
        let content_range = header("content-range");
        // A prefix ends at `last` or, for a shorter object, at its last byte.
        let expected_end = |total: u64| {
            if prefix {
                last.min(total.saturating_sub(1))
            } else {
                last
            }
        };
        let (end, total) = match content_range.and_then(parse_content_range) {
            Some((a, b, total)) if a == offset && b == expected_end(total) && b < total => {
                (b, total)
            }
            _ => {
                return Err(Fatal(
                    Other,
                    format!("Content-Range {content_range:?} does not match bytes={offset}-{last}"),
                ));
            }
        };
        let len = end - offset + 1;
        if let Some(cl) = header("content-length") {
            if cl.parse::<u64>().ok() != Some(len) {
                return Err(Fatal(
                    Other,
                    format!("Content-Length {cl} for a {len}-byte range"),
                ));
            }
        }
        let version = Version {
            etag: header("etag").map(str::to_owned),
            total,
        };
        {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            match &*seen {
                None => *seen = Some(version),
                Some(v) if *v == version => {}
                Some(_) => {
                    return Err(Fatal(
                        Changed,
                        "archive changed on the server (ETag or length differs)".into(),
                    ));
                }
            }
        }
        // Read at most `len` bytes and let the buffer grow with what actually arrives,
        // so a lying server cannot make us allocate or buffer more than requested.
        let mut body = Vec::new();
        let mut reader = resp.into_body().into_reader();
        (&mut reader)
            .take(len)
            .read_to_end(&mut body)
            .map_err(body_failure)?;
        if body.len() as u64 != len {
            return Err(Fatal(
                Other,
                format!("short body: {} of {len} bytes", body.len()),
            ));
        }
        // Without a Content-Length nothing else bounds the body, so probe for excess.
        match reader.read(&mut [0u8; 1]) {
            Ok(0) => Ok(body),
            Ok(_) => Err(Fatal(Other, "server sent more bytes than requested".into())),
            Err(e) => Err(body_failure(e)),
        }
    }

    pub(super) fn total_len(&self) -> Option<u64> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|v| v.total)
    }

    pub(super) fn read_range(&self, offset: u64, len: u64, send: SendFn) -> Result<Vec<u8>> {
        // `bytes=a-(a-1)` is not a valid range; nothing needs fetching anyway.
        if len == 0 {
            return Ok(Vec::new());
        }
        let last = offset.checked_add(len - 1).ok_or_else(|| Error::Remote {
            kind: RemoteErrorKind::Other,
            message: format!("range overflows: {offset}+{len}"),
        })?;
        self.fetch(offset, last, false, send)
    }

    pub(super) fn read_prefix(&self, max_len: u64, send: SendFn) -> Result<Vec<u8>> {
        if max_len == 0 {
            return Ok(Vec::new());
        }
        self.fetch(0, max_len - 1, true, send)
    }

    fn fetch(&self, offset: u64, last: u64, prefix: bool, send: SendFn) -> Result<Vec<u8>> {
        Self::retrying(&format!("bytes {offset}-{last}"), || {
            self.attempt(offset, last, prefix, send)
        })
    }

    fn retrying(what: &str, attempt: impl Fn() -> Attempt<Vec<u8>>) -> Result<Vec<u8>> {
        let mut retries = 0;
        loop {
            match attempt() {
                Ok(body) => return Ok(body),
                Err(Failure::Transient(..)) if retries < RETRIES => {
                    retries += 1;
                    std::thread::sleep(BACKOFF * retries);
                }
                // The URL is left out on purpose: presigned URLs carry credentials.
                Err(Failure::Transient(kind, why) | Failure::Fatal(kind, why)) => {
                    return Err(Error::Remote {
                        kind,
                        message: format!("{what}: {why}"),
                    });
                }
            }
        }
    }
}

/// `bytes a-b/total` (RFC 9110 §14.4). An unknown total (`*`) is rejected because
/// the total is part of the version identity.
fn parse_content_range(v: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?, total.parse().ok()?))
}

/// The total of an unsatisfied-range `Content-Range: bytes */total` (sent with 416).
fn unsatisfied_total(v: &str) -> Option<u64> {
    v.trim().strip_prefix("bytes */")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{parse_content_range, unsatisfied_total};

    #[test]
    fn content_range() {
        assert_eq!(parse_content_range("bytes 0-63/1000"), Some((0, 63, 1000)));
        assert_eq!(parse_content_range("bytes 0-63/*"), None);
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("items 0-63/1000"), None);
        assert_eq!(parse_content_range("bytes 0-x/1000"), None);
        assert_eq!(unsatisfied_total("bytes */0"), Some(0));
        assert_eq!(unsatisfied_total("bytes */1000"), Some(1000));
        assert_eq!(unsatisfied_total("bytes 0-1/2"), None);
    }
}
