use super::RangeSource;
use crate::{Error, Result};
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use ureq::http::Uri;
use ureq::tls::{TlsConfig, TlsProvider};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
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
/// → blocks → file data in [`RemoteArchive::get`](super::RemoteArchive::get)) protect
/// against that; a same-length replacement is then caught only where a CRC is checked.
///
/// Transport errors, 5xx and 429 are retried at most twice with a short backoff;
/// anything else, including a validation failure, fails at once.
pub struct HttpSource {
    agent: ureq::Agent,
    url: Uri,
    seen: Mutex<Option<Version>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    etag: Option<String>,
    total: u64,
}

enum Failure {
    Transient(String),
    Fatal(String),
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
        // ring keeps the build small (ureq's default, aws-lc-rs, is a large C/cmake
        // build). rustls deprecated it only because it lacks post-quantum key exchange.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(connect))
            .timeout_global(Some(request))
            // Statuses are classified below (retry or not), so they must not become errors.
            .http_status_as_error(false)
            .tls_config(tls)
            .build()
            .new_agent();
        Ok(HttpSource {
            agent,
            url: uri,
            seen: Mutex::new(None),
        })
    }

    /// One request for `bytes=offset-last`. With `prefix` (only at offset 0) the server
    /// may answer a shorter range ending at the object's end, as RFC 9110 prescribes.
    fn attempt(
        &self,
        offset: u64,
        last: u64,
        prefix: bool,
    ) -> std::result::Result<Vec<u8>, Failure> {
        use Failure::{Fatal, Transient};
        let known = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut req = self
            .agent
            .get(self.url.clone())
            .header("Range", format!("bytes={offset}-{last}"));
        // If-Match uses strong comparison, so a weak tag would always fail with 412;
        // weak tags are still compared on the response below.
        if let Some(tag) = known
            .as_ref()
            .and_then(|v| v.etag.as_deref())
            .filter(|t| !t.starts_with("W/"))
        {
            req = req.header("If-Match", tag);
        }
        let resp = req.call().map_err(|e| Transient(e.to_string()))?;
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        match status {
            206 => {}
            // Even `bytes=0-` is unsatisfiable for an empty object; its prefix is empty
            // (and the caller then finds no header). Any other 416 is a plain failure.
            416 if prefix && header("content-range").and_then(unsatisfied_total) == Some(0) => {
                return Ok(Vec::new());
            }
            412 => return Err(Fatal("archive changed on the server (412)".into())),
            429 | 500..=599 => return Err(Transient(format!("HTTP {status}"))),
            200 => return Err(Fatal("server ignored the Range request (HTTP 200)".into())),
            _ => return Err(Fatal(format!("HTTP {status}"))),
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
                return Err(Fatal(format!(
                    "Content-Range {content_range:?} does not match bytes={offset}-{last}"
                )));
            }
        };
        let len = end - offset + 1;
        if let Some(cl) = header("content-length") {
            if cl.parse::<u64>().ok() != Some(len) {
                return Err(Fatal(format!("Content-Length {cl} for a {len}-byte range")));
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
            .map_err(|e| Transient(e.to_string()))?;
        if body.len() as u64 != len {
            return Err(Fatal(format!("short body: {} of {len} bytes", body.len())));
        }
        // Without a Content-Length nothing else bounds the body, so probe for excess.
        match reader.read(&mut [0u8; 1]) {
            Ok(0) => Ok(body),
            Ok(_) => Err(Fatal("server sent more bytes than requested".into())),
            Err(e) => Err(Transient(e.to_string())),
        }
    }
}

impl RangeSource for HttpSource {
    /// Known after the first response (its `Content-Range` total).
    fn total_len(&self) -> Option<u64> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|v| v.total)
    }

    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        // `bytes=a-(a-1)` is not a valid range; nothing needs fetching anyway.
        if len == 0 {
            return Ok(Vec::new());
        }
        let last = offset
            .checked_add(len - 1)
            .ok_or_else(|| Error::Remote(format!("range overflows: {offset}+{len}")))?;
        self.fetch(offset, last, false)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        if max_len == 0 {
            return Ok(Vec::new());
        }
        self.fetch(0, max_len - 1, true)
    }
}

impl HttpSource {
    fn fetch(&self, offset: u64, last: u64, prefix: bool) -> Result<Vec<u8>> {
        let mut retries = 0;
        loop {
            match self.attempt(offset, last, prefix) {
                Ok(body) => return Ok(body),
                Err(Failure::Transient(_)) if retries < RETRIES => {
                    retries += 1;
                    std::thread::sleep(BACKOFF * retries);
                }
                // The URL is left out on purpose: presigned URLs carry credentials.
                Err(Failure::Transient(why) | Failure::Fatal(why)) => {
                    return Err(Error::Remote(format!("bytes {offset}-{last}: {why}")));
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
