//! `S3Source` against a local server that checks the signature of what it receives.

use super::*;
use crate::Archive;
use crate::remote::RemoteOptions;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(super) const SECRET: &str = "the/secret+key";
pub(super) const TOKEN: &str = "the/session+token==";

fn credentials() -> S3Credentials {
    S3Credentials {
        access_key_id: "AKID".into(),
        secret_access_key: SECRET.into(),
        session_token: Some(TOKEN.into()),
    }
}

#[derive(Clone, Debug)]
pub(super) struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = self.headers.iter().filter(|(n, _)| n == name);
        let value = found.next().map(|(_, v)| v.as_str());
        assert!(found.next().is_none(), "{name} sent twice");
        value
    }

    /// Whether the signature is right for this region and covers every header received.
    fn is_signed(&self, region: &str, credentials: &S3Credentials) -> bool {
        let others: Vec<_> = self
            .headers
            .iter()
            .filter(|(n, _)| n != "authorization")
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        let date = self.header("x-amz-date").unwrap_or_default();
        let expected = sign::authorization(&others, &self.path, region, credentials, date);
        self.method == "GET" && self.header("authorization") == Some(&expected)
    }
}

pub(super) type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

pub(super) struct Server {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    pub fn start(answer: impl Fn(&Request) -> Answer + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let requests = log.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let Some(Ok(first)) = lines.next() else {
                    continue;
                };
                let mut first = first.split(' ').map(str::to_owned);
                let request = Request {
                    method: first.next().unwrap(),
                    path: first.next().unwrap(),
                    headers: lines
                        .map_while(|l| l.ok().filter(|l| !l.is_empty()))
                        .filter_map(|l| {
                            let (n, v) = l.split_once(':')?;
                            Some((n.to_ascii_lowercase(), v.trim().to_owned()))
                        })
                        .collect(),
                };
                requests.lock().unwrap().push(request.clone());
                let (status, headers, body) = answer(&request);
                let mut out = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
                    body.len()
                );
                for (n, v) in headers {
                    out += &format!("{n}: {v}\r\n");
                }
                let mut out = (out + "\r\n").into_bytes();
                if request.method != "HEAD" {
                    out.extend_from_slice(&body);
                }
                let _ = stream.write_all(&out);
            }
        });
        Server { addr, log }
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn take_log(&self) -> Vec<Request> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    /// A source for `s3://bucket/key` in `region` here.
    fn source(&self, key: &str, region: &str) -> S3Source {
        self.source_with(key, region, || Ok(credentials()))
    }

    fn source_with(
        &self,
        key: &str,
        region: &str,
        credentials: impl Fn() -> std::result::Result<
            S3Credentials,
            Box<dyn std::error::Error + Send + Sync>,
        > + Send
        + Sync
        + 'static,
    ) -> S3Source {
        let options = S3Options {
            region: Some(region.into()),
            endpoint: Some(self.endpoint()),
            credentials: Some(Box::new(credentials)),
        };
        S3Source::new(&format!("s3://bucket/{key}"), options).unwrap()
    }
}

/// The range asked for, as a server that has `data`.
fn ranged(data: &[u8], request: &Request) -> Answer {
    let range = request.header("range").unwrap();
    let (a, b) = range
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
    let b = b.min(data.len() - 1);
    let headers = vec![
        ("ETag", "\"v1\"".to_owned()),
        ("Content-Range", format!("bytes {a}-{b}/{}", data.len())),
    ];
    (206, headers, data[a..=b].to_vec())
}

/// An error as S3 sends it. A real one can repeat parts of the request.
fn s3_error(status: u16, code: &str) -> Answer {
    let body = format!(
        "<?xml version=\"1.0\"?>\n<Error><Code>{code}</Code><Message>m</Message>\
         <Echo>{TOKEN}</Echo></Error>"
    );
    (status, vec![], body.into_bytes())
}

/// The kind and the message, which must not have a secret in it.
fn remote_err(r: Result<Vec<u8>>) -> (RemoteErrorKind, String) {
    let e = r.unwrap_err();
    for text in [e.to_string(), format!("{e:?}")] {
        for secret in [SECRET, TOKEN, "Signature=", "authorization"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    match e {
        Error::Remote { kind, message } => (kind, message),
        e => panic!("{e:?}"),
    }
}

#[test]
fn every_request_is_signed_with_all_its_headers() {
    let data: Vec<u8> = (0..1000).map(|i| i as u8).collect();
    for (key, path) in [
        ("a/b.corfs", "/bucket/a/b.corfs"),
        ("100% a+b.corfs", "/bucket/100%25%20a%2Bb.corfs"),
        ("a%20b?c#d", "/bucket/a%2520b%3Fc%23d"),
        ("日本.corfs", "/bucket/%E6%97%A5%E6%9C%AC.corfs"),
        ("/a//b/../c", "/bucket//a//b/../c"),
    ] {
        let object = data.clone();
        let srv = Server::start(move |r| ranged(&object, r));
        let s = srv.source(key, "eu-west-1");
        assert_eq!(s.read_prefix(100).unwrap(), data[..100]);
        assert_eq!(s.read_range(500, 10).unwrap(), data[500..510]);
        assert_eq!(s.total_len(), Some(1000));
        let log = srv.take_log();
        assert_eq!(log.len(), 2);
        for r in &log {
            assert!(r.is_signed("eu-west-1", &credentials()), "{r:?}");
            assert_eq!(r.path, path);
            assert_eq!(r.header("host"), Some(&*srv.addr.to_string()));
            assert_eq!(r.header("x-amz-security-token"), Some(TOKEN));
        }
        assert_eq!(log[0].header("range"), Some("bytes=0-99"));
        assert_eq!(log[1].header("range"), Some("bytes=500-509"));
        assert_eq!(log[1].header("if-match"), Some("\"v1\""));
    }
}

#[test]
fn an_archive_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let mut w = crate::ArchiveWriter::create(&path, crate::WriteOptions::default()).unwrap();
    w.add("a.txt", &mut &b"hello"[..]).unwrap();
    w.finish().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let srv = Server::start(move |r| ranged(&bytes, r));
    let a = Archive::open_remote(srv.source("t", "x"), RemoteOptions::default()).unwrap();
    assert_eq!(a.get("a.txt").unwrap().as_deref(), Some(&b"hello"[..]));
}

/// A signature holds its time, and the credentials may have been renewed meanwhile.
#[test]
fn a_retry_is_signed_anew() {
    let requests = AtomicUsize::new(0);
    let srv = Server::start(move |r| {
        if requests.fetch_add(1, Ordering::SeqCst) < 2 {
            return s3_error(503, "SlowDown");
        }
        ranged(b"0123456789", r)
    });
    let nth = |n: usize| S3Credentials {
        access_key_id: format!("KEY{n}"),
        secret_access_key: format!("secret {n}"),
        session_token: None,
    };
    let calls = AtomicUsize::new(0);
    let s = srv.source_with("k", "x", move || {
        Ok(nth(calls.fetch_add(1, Ordering::SeqCst)))
    });
    assert_eq!(s.read_range(2, 3).unwrap(), b"234");
    let log = srv.take_log();
    assert_eq!(log.len(), 3);
    for (i, r) in log.iter().enumerate() {
        assert!(r.is_signed("x", &nth(i)), "{i}: {r:?}");
        assert_eq!(r.header("x-amz-security-token"), None);
    }
}

#[test]
fn a_redirect_is_not_followed() {
    for status in [301, 302, 307, 308] {
        let other = Server::start(|r| ranged(b"0123456789", r));
        let location = format!("{}/bucket/k", other.endpoint());
        let srv = Server::start(move |_| (status, vec![("Location", location.clone())], vec![]));
        let (kind, why) = remote_err(srv.source("k", "x").read_range(0, 5));
        assert_eq!(kind, RemoteErrorKind::Other, "{why}");
        assert!(why.contains(&status.to_string()), "{why}");
        assert!(other.take_log().is_empty(), "{status}");
    }
}

#[test]
fn errors_have_a_kind_and_the_code_of_s3() {
    use RemoteErrorKind::*;
    for (status, code, kind, requests, message) in [
        (
            403,
            "AccessDenied",
            Denied,
            1,
            "HTTP 403 (AccessDenied): no permission, or no such object",
        ),
        (
            403,
            "",
            Denied,
            1,
            "HTTP 403: no permission, or no such object",
        ),
        (
            403,
            "SignatureDoesNotMatch",
            Denied,
            1,
            "HTTP 403 (SignatureDoesNotMatch)",
        ),
        (400, "ExpiredToken", Denied, 1, "HTTP 400 (ExpiredToken)"),
        (400, "InvalidRequest", Other, 1, "HTTP 400 (InvalidRequest)"),
        (404, "NoSuchKey", NotFound, 1, "HTTP 404 (NoSuchKey)"),
        (503, "SlowDown", Other, 3, "HTTP 503 (SlowDown)"),
        // Not a code, so nothing of it is shown.
        (400, TOKEN, Other, 1, "HTTP 400"),
        (
            412,
            "PreconditionFailed",
            Changed,
            1,
            "archive changed on the server (412)",
        ),
    ] {
        let srv = Server::start(move |_| s3_error(status, code));
        let got = remote_err(srv.source("k", "x").read_range(0, 5));
        assert_eq!(got, (kind, format!("bytes 0-4: {message}")));
        assert_eq!(srv.take_log().len(), requests, "{message}");
    }
}

#[test]
fn unusable_credentials_make_no_request() {
    let srv = Server::start(|r| ranged(b"0123456789", r));
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let s = srv.source_with("k", "x", move || {
        counted.fetch_add(1, Ordering::SeqCst);
        Err("the login has expired".into())
    });
    let (kind, why) = remote_err(s.read_range(0, 5));
    assert_eq!(kind, RemoteErrorKind::Denied);
    assert!(why.ends_with("the login has expired"), "{why}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "not retried");

    let s = srv.source_with("k", "x", || {
        Ok(S3Credentials {
            session_token: Some(format!("{TOKEN}\n")),
            ..credentials()
        })
    });
    assert_eq!(remote_err(s.read_range(0, 5)).0, RemoteErrorKind::Denied);
    assert!(srv.take_log().is_empty());
}

#[test]
fn debug_hides_the_secrets() {
    let text = format!("{:?}", credentials());
    assert!(text.contains("AKID"), "{text}");
    assert!(!text.contains(SECRET) && !text.contains(TOKEN), "{text}");
}

fn options(endpoint: Option<&str>) -> S3Options {
    S3Options {
        region: Some("ap-northeast-1".into()),
        endpoint: endpoint.map(str::to_owned),
        credentials: Some(Box::new(|| Ok(credentials()))),
    }
}

#[test]
fn addresses() {
    let address = |bucket: &str, region: &str, endpoint| {
        let s = S3Source::new(&format!("s3://{bucket}/k"), options(endpoint)).unwrap();
        let a = s.address(Some(region));
        a.origin + &a.path
    };
    for (bucket, region, endpoint, expected) in [
        (
            "my-b1",
            "eu-west-1",
            None,
            "https://my-b1.s3.eu-west-1.amazonaws.com",
        ),
        (
            "my.b",
            "eu-west-1",
            None,
            "https://s3.eu-west-1.amazonaws.com/my.b",
        ),
        (
            "My_b",
            "us-east-1",
            None,
            "https://s3.us-east-1.amazonaws.com/My_b",
        ),
        (
            "b",
            "cn-north-1",
            None,
            "https://b.s3.cn-north-1.amazonaws.com.cn",
        ),
        (
            "b",
            "x",
            Some("http://localhost:9000/"),
            "http://localhost:9000/b",
        ),
        ("b", "x", Some("https://h#f"), "https://h/b"),
    ] {
        assert_eq!(address(bucket, region, endpoint), expected);
    }
    let s = S3Source::new("s3://my-b1/k", options(None)).unwrap();
    assert_eq!(s.address(None).origin, "https://my-b1.s3.amazonaws.com");
}

#[test]
fn bad_arguments_are_refused() {
    let refused = |url: &str, options| {
        let e = S3Source::new(url, options).err();
        assert!(matches!(e, Some(Error::InvalidInput(_))), "{url}: {e:?}");
    };
    for url in [
        "s3://bucket",
        "s3://bucket/",
        "s3:///key",
        "https://bucket/key",
        "bucket/key",
        "s3://user@host/key",
        "s3://arn:aws:s3:::bucket/key",
    ] {
        refused(url, options(None));
    }
    for endpoint in [
        "localhost:9000",
        "ftp://h",
        "http://h/path",
        "http://h/?q",
        "http://u:p@h",
    ] {
        refused("s3://b/k", options(Some(endpoint)));
    }
    for region in ["", "evil.example/", "a b"] {
        let region = Some(region.into());
        refused(
            "s3://b/k",
            S3Options {
                region,
                ..options(None)
            },
        );
    }
}

/// Finds these variables instead of the real environment, and no container or instance.
fn env(vars: &'static [(&str, &str)]) -> Arc<Finder> {
    let var = |name: &str| {
        let mut found = vars.iter().filter(|(n, _)| *n == name);
        found.next().map(|(_, v)| (*v).to_owned())
    };
    let mut finder = Finder::new(Box::new(var), Box::new(unix_time));
    finder.ec2 = "http://127.0.0.1:1".into();
    Arc::new(finder)
}

#[test]
fn environment_variables() {
    let source = |endpoint, vars| {
        let options = S3Options {
            endpoint: Some(endpoint),
            ..Default::default()
        };
        S3Source::with_finder("s3://bucket/k", options, env(vars))
    };
    let srv = Server::start(|r| ranged(b"0123456789", r));
    for (vars, region) in [
        (
            &[
                ("AWS_ACCESS_KEY_ID", "AKID"),
                ("AWS_SECRET_ACCESS_KEY", SECRET),
                ("AWS_SESSION_TOKEN", TOKEN),
                ("AWS_REGION", "r-1"),
                ("AWS_DEFAULT_REGION", "r-2"),
            ],
            "r-1",
        ),
        (
            &[
                ("AWS_ACCESS_KEY_ID", "AKID"),
                ("AWS_SECRET_ACCESS_KEY", SECRET),
                ("AWS_SESSION_TOKEN", TOKEN),
                ("AWS_REGION", ""),
                ("AWS_DEFAULT_REGION", "r-2"),
            ],
            "r-2",
        ),
    ] {
        let s = source(srv.endpoint(), vars).unwrap();
        s.read_range(0, 5).unwrap();
        let log = srv.take_log();
        assert_eq!(log.len(), 1);
        assert!(log[0].is_signed(region, &credentials()), "{:?}", log[0]);
    }

    // Without credentials nothing is sent, not even the question for the region.
    let s = source(srv.endpoint(), &[]).unwrap();
    let (kind, why) = remote_err(s.read_range(0, 5));
    assert_eq!(kind, RemoteErrorKind::Denied);
    assert!(why.contains("AWS_ACCESS_KEY_ID is not set"), "{why}");
    assert!(srv.take_log().is_empty());

    let bad = source(srv.endpoint(), &[("AWS_REGION", "evil.example/")]);
    assert!(matches!(bad.err(), Some(Error::InvalidInput(_))));
}

/// A bucket in the region "right", which HEAD tells as `told`.
fn regional(refusal: (u16, &'static str), told: Option<&'static str>) -> Server {
    Server::start(move |r| {
        if r.method == "HEAD" {
            assert_eq!(r.path, "/bucket");
            for name in ["authorization", "x-amz-security-token"] {
                assert_eq!(r.header(name), None);
            }
            let headers = told.map(|t| ("x-amz-bucket-region", t.to_owned()));
            return (403, headers.into_iter().collect(), vec![]);
        }
        if r.is_signed("right", &credentials()) {
            ranged(b"0123456789", r)
        } else {
            s3_error(refusal.0, refusal.1)
        }
    })
}

fn methods(srv: &Server) -> Vec<String> {
    srv.take_log().into_iter().map(|r| r.method).collect()
}

#[test]
fn the_region_is_found_out_or_corrected_once() {
    let malformed = (400, "AuthorizationHeaderMalformed");
    // Not known: asked before the first read, and only then.
    let srv = regional(malformed, Some("right"));
    let options = S3Options {
        endpoint: Some(srv.endpoint()),
        credentials: Some(Box::new(|| Ok(credentials()))),
        ..Default::default()
    };
    let s = S3Source::with_finder("s3://bucket/k", options, env(&[])).unwrap();
    assert_eq!(s.read_range(0, 5).unwrap(), b"01234");
    assert_eq!(s.read_range(5, 5).unwrap(), b"56789");
    assert_eq!(methods(&srv), ["HEAD", "GET", "GET"]);

    // Wrong: corrected, and kept.
    for refusal in [
        malformed,
        (301, "PermanentRedirect"),
        (307, "TemporaryRedirect"),
    ] {
        let srv = regional(refusal, Some("right"));
        let s = srv.source("k", "wrong");
        assert_eq!(s.read_range(0, 5).unwrap(), b"01234");
        assert_eq!(s.read_range(5, 5).unwrap(), b"56789");
        assert_eq!(methods(&srv), ["GET", "HEAD", "GET", "GET"]);
    }

    // The answer does not help: another wrong one, the one we had, none, or one that is
    // not a region (it would become part of a host name). Asked once all the same.
    for (told, first) in [
        (Some("wrong-too"), &["GET", "HEAD", "GET"][..]),
        (Some("wrong"), &["GET", "HEAD"]),
        (None, &["GET", "HEAD"]),
        (Some("evil.example/"), &["GET", "HEAD"]),
    ] {
        let srv = regional(malformed, told);
        let s = srv.source("k", "wrong");
        let (kind, why) = remote_err(s.read_range(0, 5));
        assert_eq!(kind, RemoteErrorKind::Other);
        assert!(why.contains("AuthorizationHeaderMalformed"), "{why}");
        assert!(why.contains("region wrong"), "{why}");
        assert_eq!(methods(&srv), first, "{told:?}");
        remote_err(s.read_range(0, 5));
        assert_eq!(methods(&srv), ["GET"], "{told:?}");
    }

    // A refusal for another reason is not about the region.
    let srv = regional((403, "AccessDenied"), Some("right"));
    remote_err(srv.source("k", "wrong").read_range(0, 5));
    assert_eq!(methods(&srv), ["GET"]);
}

#[test]
fn concurrent_reads_ask_for_the_region_once() {
    let srv = regional((301, "PermanentRedirect"), Some("right"));
    let s = srv.source("k", "wrong");
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| assert_eq!(s.read_range(0, 5).unwrap(), b"01234"));
        }
    });
    let heads = methods(&srv).iter().filter(|m| *m == "HEAD").count();
    assert_eq!(heads, 1);
}

#[test]
fn an_unknown_region_that_the_server_does_not_tell() {
    for (status, kind, requests) in [
        (400, RemoteErrorKind::Other, 1),
        (404, RemoteErrorKind::NotFound, 1),
        (503, RemoteErrorKind::Other, 3),
    ] {
        let srv = Server::start(move |_| (status, vec![], vec![]));
        let options = S3Options {
            endpoint: Some(srv.endpoint()),
            credentials: Some(Box::new(|| Ok(credentials()))),
            ..Default::default()
        };
        let s = S3Source::with_finder("s3://bucket/k", options, env(&[])).unwrap();
        let (got, why) = remote_err(s.read_range(0, 5));
        assert_eq!(got, kind, "{why}");
        assert!(why.contains("region"), "{why}");
        assert_eq!(methods(&srv), vec!["HEAD"; requests]);
    }
}

/// The region of the EC2 instance is used without asking S3, and corrected if the bucket
/// is elsewhere.
#[test]
fn the_region_of_the_instance_comes_before_asking() {
    for (region, expected) in [
        ("right", &["GET", "GET"][..]),
        ("wrong", &["GET", "HEAD", "GET", "GET"]),
    ] {
        let ec2 = Server::start(move |r| {
            let body = match r.path.as_str() {
                "/latest/api/token" => "t".to_owned(),
                "/latest/meta-data/iam/security-credentials/" => "role".to_owned(),
                "/latest/meta-data/placement/region" => region.to_owned(),
                _ => format!(
                    r#"{{"AccessKeyId":"AKID","SecretAccessKey":"{SECRET}","Token":"{TOKEN}"}}"#
                ),
            };
            (200, vec![], body.into_bytes())
        });
        let srv = regional((301, "PermanentRedirect"), Some("right"));
        let mut finder = Finder::new(Box::new(|_| None), Box::new(unix_time));
        finder.ec2 = ec2.endpoint();
        let options = S3Options {
            endpoint: Some(srv.endpoint()),
            ..Default::default()
        };
        let s = S3Source::with_finder("s3://bucket/k", options, Arc::new(finder)).unwrap();
        assert_eq!(s.read_range(0, 5).unwrap(), b"01234");
        assert_eq!(s.read_range(5, 5).unwrap(), b"56789");
        assert_eq!(methods(&srv), expected);
        assert_eq!(ec2.take_log().len(), 4, "asked once for both reads");
    }
}
