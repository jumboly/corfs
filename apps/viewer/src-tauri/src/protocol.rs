//! The `corfs:` URI scheme: file bytes straight from the mapping to the WebView, so
//! `<img src>` works and large files are read by `Range` instead of JSON IPC.
//!
//! URL forms. The UI builds URLs with Tauri's `convertFileSrc`, which yields
//! `corfs://localhost/<id>%2F<path>` on macOS and Linux and
//! `http://corfs.localhost/<id>%2F<path>` on Windows and Android (WebView2 cannot
//! register real custom schemes, so Tauri maps them onto that host). The WebView only
//! routes requests for this scheme to this handler, so the handler looks at the URL
//! path alone and ignores scheme and host: every form decodes the same way. Literal
//! `/` separators are accepted too (`/<id>/<path>`), since the path is decoded as a
//! whole before it is split.
//!
//! Security rules (archive content is untrusted, docs/viewer-plan.md §5):
//! - `Content-Type` comes only from [`content_type`]: a few raster image types by
//!   extension, otherwise `application/octet-stream` (text previews are decoded by the
//!   UI from bytes, in the encoding it picks). Nothing is ever served as HTML, SVG,
//!   script or CSS.
//! - Every response carries `X-Content-Type-Options: nosniff` and a sandboxing CSP,
//!   so even a direct navigation to a URL cannot turn content into a document.
//! - The path must pass spec §6.1 validation before any lookup; an unknown archive id,
//!   a missing file or a directory is 404.
//! - Bodies are copies (the response type owns its bytes), so their size is capped.
//!
//! A remote archive (stage 3a) is served the same way, from the Rust side: only the
//! requested range is fetched from the server (one request), never the whole file
//! first. The WebView never talks to the network itself.

use crate::error::{AppError, ErrorKind};
use crate::listing::check_path;
use crate::preview::image_type;
use crate::registry::{ArchiveId, Registry};
use percent_encoding::percent_decode_str;
use tauri::http::{HeaderValue, Method, Request, Response, StatusCode, header};

pub const SCHEME: &str = "corfs";

/// Largest body one response copies out of the mapping. An open-ended or larger range
/// is shortened to this (a 206 may cover less than was asked; `Content-Range` says
/// what was sent); a whole-file request for a larger file is refused with 413.
pub const MAX_BODY: u64 = 256 << 20;

/// Origins the app's own pages are served from; only they may read responses with
/// `fetch`. (`<img>` needs no CORS.) The dev server origin is allowed in debug builds.
const APP_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    #[cfg(debug_assertions)]
    "http://localhost:1420",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    /// Not a range this parser understands. RFC 9110 §14.2 lets a server ignore such
    /// a header, which is what the handler does.
    Malformed,
    /// More than one range. Refused (416) rather than answered with
    /// `multipart/byteranges`, which nothing in the app needs.
    MultiRange,
    /// Syntactically fine, but no byte of it is in the file.
    Unsatisfiable,
}

/// Parses a `Range` header against a file of `len` bytes. Returns the inclusive byte
/// range to send (end clamped to the file), per RFC 9110 §14.1.2.
pub fn parse_range(value: &str, len: u64) -> Result<(u64, u64), RangeError> {
    let value = value.trim();
    let (unit, set) = value.split_once('=').ok_or(RangeError::Malformed)?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeError::Malformed);
    }
    if set.contains(',') {
        return Err(RangeError::MultiRange);
    }
    let (first, last) = set.trim().split_once('-').ok_or(RangeError::Malformed)?;
    let num = |s: &str| -> Result<u64, RangeError> {
        // `u64::from_str` would accept a leading '+'.
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RangeError::Malformed);
        }
        s.parse().map_err(|_| RangeError::Malformed)
    };
    if first.is_empty() {
        // Suffix range: the last `n` bytes.
        let n = num(last)?;
        if n == 0 || len == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        return Ok((len.saturating_sub(n), len - 1));
    }
    let start = num(first)?;
    let end = if last.is_empty() {
        None
    } else {
        Some(num(last)?)
    };
    if end.is_some_and(|e| e < start) {
        return Err(RangeError::Malformed);
    }
    if start >= len {
        return Err(RangeError::Unsatisfiable);
    }
    Ok((start, end.map_or(len - 1, |e| e.min(len - 1))))
}

/// The only content types this scheme ever sends.
pub fn content_type(path: &str) -> &'static str {
    image_type(path).unwrap_or("application/octet-stream")
}

/// Splits the request path into archive id and archive path.
fn parse_target(uri_path: &str) -> Result<(ArchiveId, String), StatusCode> {
    let raw = uri_path.strip_prefix('/').unwrap_or(uri_path);
    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (id, path) = decoded.split_once('/').ok_or(StatusCode::NOT_FOUND)?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StatusCode::NOT_FOUND);
    }
    let id = id.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    // The root (`""`) is a directory, never a file.
    if path.is_empty() || check_path(path).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((id, path.to_owned()))
}

pub fn handle(reg: &Registry, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| APP_ORIGINS.contains(o))
        .map(str::to_owned);
    let mut res = respond(reg, req);
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    // Ids are per process, so a cached response could belong to another archive
    // after a restart.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(o) = origin.and_then(|o| HeaderValue::from_str(&o).ok()) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(
                "Content-Range, Content-Length, Accept-Ranges, X-Content-Type-Options",
            ),
        );
    }
    res
}

fn plain(status: StatusCode, msg: &str) -> Response<Vec<u8>> {
    let mut r = Response::new(msg.as_bytes().to_vec());
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

fn respond(reg: &Registry, req: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let head = match *req.method() {
        Method::GET => false,
        Method::HEAD => true,
        Method::OPTIONS => {
            // CORS preflight for a `fetch` with a `Range` header.
            let mut r = plain(StatusCode::NO_CONTENT, "");
            r.body_mut().clear();
            let h = r.headers_mut();
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, HEAD"),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Range"),
            );
            return r;
        }
        _ => {
            let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
            r.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static("GET, HEAD, OPTIONS"),
            );
            return r;
        }
    };
    let (id, path) = match parse_target(req.uri().path()) {
        Ok(t) => t,
        Err(s) => return plain(s, "bad path"),
    };
    let opened = match reg.get(id) {
        Ok(o) => o,
        Err(e) if e.kind == ErrorKind::Changed => {
            return plain(StatusCode::GONE, "archive changed");
        }
        Err(_) => return plain(StatusCode::NOT_FOUND, "no such archive"),
    };
    let data = match opened.archive.open_file(&path).map_err(AppError::from) {
        Ok(Some(d)) => d,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "no such file"),
        Err(e) if e.kind == ErrorKind::Corrupt => {
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "corrupt archive");
        }
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "read failed"),
    };
    let len = data.len();
    let range = req
        .headers()
        .get(header::RANGE)
        .map(|v| v.to_str().unwrap_or("?"));
    // A zero-length file has no satisfiable range (RFC 9110), yet "the first N bytes"
    // of it is a reasonable question with an empty answer: the Range is ignored.
    let range = match range.filter(|_| len > 0).map(|v| parse_range(v, len)) {
        None | Some(Err(RangeError::Malformed)) => None,
        Some(Ok(r)) => Some(r),
        Some(Err(RangeError::Unsatisfiable | RangeError::MultiRange)) => {
            let mut r = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return r;
        }
    };
    let (status, start, end) = match range {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e.min(s + MAX_BODY - 1)),
        None if len > MAX_BODY => return plain(StatusCode::PAYLOAD_TOO_LARGE, "file too large"),
        None => (StatusCode::OK, 0, len.saturating_sub(1)),
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };
    let body = if head || body_len == 0 {
        Vec::new()
    } else {
        match crate::source::read(&data, start, body_len) {
            Ok(b) if b.len() as u64 == body_len => b,
            Ok(_) => return plain(StatusCode::INTERNAL_SERVER_ERROR, "short read"),
            Err(_) => return plain(StatusCode::BAD_GATEWAY, "read failed"),
        }
    };
    let mut r = Response::new(body);
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&path)),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(body_len));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}"))
    {
        h.insert(header::CONTENT_RANGE, v);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::pack;
    use RangeError::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Ok((0, 9)));
        assert_eq!(parse_range("bytes=10-", 100), Ok((10, 99)));
        assert_eq!(
            parse_range("bytes=90-200", 100),
            Ok((90, 99)),
            "end clamped"
        );
        assert_eq!(parse_range("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(
            parse_range("bytes=-1000", 100),
            Ok((0, 99)),
            "suffix longer than file"
        );
        assert_eq!(parse_range("bytes=99-99", 100), Ok((99, 99)));
        assert_eq!(
            parse_range(" Bytes = 1-2 ", 100),
            Ok((1, 2)),
            "unit is case-insensitive"
        );
        assert_eq!(parse_range("bytes=100-", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=100-200", 100), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=-0", 100), Err(Unsatisfiable));
        // Zero-length file: nothing is satisfiable.
        assert_eq!(parse_range("bytes=0-", 0), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=-5", 0), Err(Unsatisfiable));
        assert_eq!(parse_range("bytes=0-0,5-9", 100), Err(MultiRange));
        assert_eq!(parse_range("bytes=0-0, -1", 100), Err(MultiRange));
        for bad in [
            "",
            "bytes",
            "bytes=",
            "bytes=-",
            "bytes=a-b",
            "bytes=5-1",
            "bytes=+1-2",
            "bytes=1-+2",
            "items=0-1",
            "bytes=0x1-2",
            "bytes=1 -2",
            "bytes=99999999999999999999-",
            "bytes=0-1-2",
        ] {
            assert_eq!(parse_range(bad, 100), Err(Malformed), "{bad:?}");
        }
    }

    #[test]
    fn content_types_never_executable() {
        for n in [
            "a.svg", "a.SVG", "a.html", "a.htm", "a.xhtml", "a.js", "a.mjs", "a.css", "a.xml",
            "a.pdf", "a",
        ] {
            assert_eq!(content_type(n), "application/octet-stream", "{n}");
        }
        assert_eq!(content_type("a/b.PNG"), "image/png");
        assert_eq!(content_type("a.jpg"), "image/jpeg");
        assert_eq!(content_type("a.webp"), "image/webp");
    }

    fn setup() -> (tempfile::TempDir, Registry, u32) {
        let dir = tempfile::tempdir().unwrap();
        let p = pack(
            dir.path(),
            "a.corfs",
            &[
                ("img/p.png", b"\x89PNG0123456789"),
                ("t/page.html", b"<script>alert(1)</script>"),
                ("t/empty.txt", b""),
                ("地図/東京 1%.txt", "とうきょう".as_bytes()),
            ],
            false,
        );
        let reg = Registry::default();
        let (id, _) = reg.open(&p, None).unwrap();
        (dir, reg, id)
    }

    fn req(method: &str, uri: &str, range: Option<&str>) -> Request<Vec<u8>> {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(r) = range {
            b = b.header("range", r);
        }
        b.body(Vec::new()).unwrap()
    }

    fn get(reg: &Registry, uri: &str, range: Option<&str>) -> Response<Vec<u8>> {
        handle(reg, &req("GET", uri, range))
    }

    fn hdr<'a>(r: &'a Response<Vec<u8>>, name: &str) -> Option<&'a str> {
        r.headers().get(name).map(|v| v.to_str().unwrap())
    }

    #[test]
    fn serves_files_with_safe_headers() {
        let (_d, reg, id) = setup();
        // Both URL forms, and both separator spellings.
        for uri in [
            format!("corfs://localhost/{id}%2Fimg%2Fp.png"),
            format!("http://corfs.localhost/{id}%2Fimg%2Fp.png"),
            format!("corfs://localhost/{id}/img/p.png"),
        ] {
            let r = get(&reg, &uri, None);
            assert_eq!(r.status(), 200, "{uri}");
            assert_eq!(r.body(), b"\x89PNG0123456789");
            assert_eq!(hdr(&r, "content-type"), Some("image/png"));
            assert_eq!(hdr(&r, "x-content-type-options"), Some("nosniff"));
            assert_eq!(hdr(&r, "content-length"), Some("14"));
            assert!(
                hdr(&r, "content-security-policy")
                    .unwrap()
                    .contains("sandbox")
            );
        }
        let r = get(
            &reg,
            &format!("corfs://localhost/{id}%2Ft%2Fpage.html"),
            None,
        );
        assert_eq!(hdr(&r, "content-type"), Some("application/octet-stream"));
        let r = get(
            &reg,
            &format!("corfs://localhost/{id}%2Ft%2Fpage.html?text=1"),
            None,
        );
        assert_eq!(
            hdr(&r, "content-type"),
            Some("application/octet-stream"),
            "a query cannot change the type"
        );
        // Japanese name with a space and a literal '%', percent-encoded as the UI does.
        let r = get(
            &reg,
            &format!("corfs://localhost/{id}%2F%E5%9C%B0%E5%9B%B3%2F%E6%9D%B1%E4%BA%AC%201%25.txt"),
            None,
        );
        assert_eq!(r.status(), 200);
        assert_eq!(r.body(), "とうきょう".as_bytes());
    }

    #[test]
    fn range_responses() {
        let (_d, reg, id) = setup();
        let u = format!("corfs://localhost/{id}%2Fimg%2Fp.png");
        let r = get(&reg, &u, Some("bytes=4-7"));
        assert_eq!(r.status(), 206);
        assert_eq!(r.body(), b"0123");
        assert_eq!(hdr(&r, "content-range"), Some("bytes 4-7/14"));
        assert_eq!(hdr(&r, "content-length"), Some("4"));
        let r = get(&reg, &u, Some("bytes=-2"));
        assert_eq!(
            (r.status().as_u16(), r.body().as_slice()),
            (206, &b"89"[..])
        );
        let r = get(&reg, &u, Some("bytes=14-"));
        assert_eq!(r.status(), 416);
        assert_eq!(hdr(&r, "content-range"), Some("bytes */14"));
        let r = get(&reg, &u, Some("bytes=0-1,4-5"));
        assert_eq!(r.status(), 416, "multi-range is refused");
        let r = get(&reg, &u, Some("bytes=nonsense"));
        assert_eq!(r.status(), 200, "a malformed Range is ignored");
        assert_eq!(r.body().len(), 14);
        // Zero-length file: any Range gives the (empty) whole file.
        let e = format!("corfs://localhost/{id}%2Ft%2Fempty.txt");
        for range in [None, Some("bytes=0-65535"), Some("bytes=-5")] {
            let r = get(&reg, &e, range);
            assert_eq!(r.status(), 200, "{range:?}");
            assert!(r.body().is_empty());
            assert_eq!(hdr(&r, "content-length"), Some("0"));
        }
        // HEAD: headers only.
        let r = handle(&reg, &req("HEAD", &u, Some("bytes=0-3")));
        assert_eq!(r.status(), 206);
        assert!(r.body().is_empty());
        assert_eq!(hdr(&r, "content-length"), Some("4"));
        let r = handle(&reg, &req("POST", &u, None));
        assert_eq!(r.status(), 405);
        let r = handle(&reg, &req("OPTIONS", &u, None));
        assert_eq!(r.status(), 204);
    }

    #[test]
    fn rejects_bad_paths_and_unknown_targets() {
        let (_d, reg, id) = setup();
        let status = |p: &str| {
            get(&reg, &format!("corfs://localhost/{p}"), None)
                .status()
                .as_u16()
        };
        // Traversal-looking paths, however spelled, fail validation before any lookup.
        for p in [
            format!("{id}%2F..%2Fimg%2Fp.png"),
            format!("{id}%2Fimg%2F..%2Fimg%2Fp.png"),
            format!("{id}%2F%2E%2E%2Fx"),
            format!("{id}/img/./p.png"),
            format!("{id}%2F%2Fimg%2Fp.png"),
            format!("{id}%2Fimg%2Fp.png%2F"),
            format!("{id}%2Fimg%00p.png"),
            format!("{id}%2Fimg%2F%FF.png"),
            format!("{id}%2F"),
        ] {
            assert_eq!(status(&p), 400, "{p}");
        }
        // Malformed percent-encodings are taken literally by the decoder, so they can
        // only miss (a name with a literal '%').
        assert_eq!(status(&format!("{id}%2Fimg%2Fp%2.png")), 404);
        assert_eq!(status(&format!("{id}%2Fimg%2Fp%zz.png")), 404);
        assert_eq!(
            status(&format!("{id}%2Fimg")),
            404,
            "a directory is not served"
        );
        assert_eq!(status(&format!("{id}%2Fimg%2Fnope.png")), 404);
        assert_eq!(status("999%2Fimg%2Fp.png"), 404, "unknown archive");
        assert_eq!(status("x%2Fimg%2Fp.png"), 404);
        assert_eq!(status("-1%2Fimg%2Fp.png"), 404);
        assert_eq!(status(""), 404);
        assert_eq!(status(&id.to_string()), 404);
        reg.close(id);
        assert_eq!(
            status(&format!("{id}%2Fimg%2Fp.png")),
            404,
            "closed archive"
        );
    }

    #[test]
    fn cors_only_for_app_origins() {
        let (_d, reg, id) = setup();
        let u = format!("corfs://localhost/{id}%2Fimg%2Fp.png");
        let with_origin = |o: &str| {
            let mut r = req("GET", &u, None);
            r.headers_mut()
                .insert("origin", HeaderValue::from_str(o).unwrap());
            handle(&reg, &r)
        };
        let r = with_origin("tauri://localhost");
        assert_eq!(
            hdr(&r, "access-control-allow-origin"),
            Some("tauri://localhost")
        );
        let r = with_origin("https://example.com");
        assert_eq!(hdr(&r, "access-control-allow-origin"), None);
    }
}
