//! `Archive::open_url`. How `S3Source` talks to a server is tested next to its code.
#![cfg(feature = "s3")]

use corfs::remote::RemoteErrorKind;
use corfs::{Archive, Error};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

#[test]
fn open_url_refuses_local_paths_and_other_schemes() {
    for url in [
        "data.corfs",
        "/data/a.corfs",
        "C:\\data\\a.corfs",
        "C:/data/a.corfs",
        "file:///data/a.corfs",
        "ftp://host/a.corfs",
        "s3://bucket",
        "",
    ] {
        let e = Archive::open_url(url).err();
        assert!(matches!(e, Some(Error::InvalidInput(_))), "{url}: {e:?}");
    }
}

#[test]
fn open_url_opens_http() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.corfs");
    let mut w = corfs::ArchiveWriter::create(&path, corfs::WriteOptions::default()).unwrap();
    w.add("a.txt", &mut &b"hello"[..]).unwrap();
    w.finish().unwrap();
    let data = std::fs::read(&path).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&stream);
        let n = data.len();
        let head = format!(
            "HTTP/1.1 206 X\r\nConnection: close\r\nContent-Range: bytes 0-{}/{n}\r\n\r\n",
            n - 1
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&data).unwrap();
    });
    let a = Archive::open_url(&format!("HTTP://{addr}/t.corfs")).unwrap();
    assert_eq!(a.get("a.txt").unwrap().as_deref(), Some(&b"hello"[..]));
    server.join().unwrap();
}

/// The request line and the headers.
fn read_head(stream: &std::net::TcpStream) -> Vec<String> {
    let lines = BufReader::new(stream).lines().map_while(|l| l.ok());
    lines.take_while(|l| !l.is_empty()).collect()
}

const CHILD: &str = "CORFS_TEST_OPEN_URL_CHILD";

/// The real environment is used. It is set for a child process (this test again), so that
/// no other test sees it; the child's requests end at a proxy here, not at AWS.
#[test]
fn open_url_uses_the_environment() {
    if std::env::var_os(CHILD).is_some() {
        match Archive::open_url("s3://bucket/k.corfs").err().unwrap() {
            Error::Remote { kind, message } => println!("child: {kind:?} {message}"),
            e => panic!("{e:?}"),
        }
        return;
    }
    let child = |vars: &[(&str, &str)]| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "open_url_uses_the_environment", "--nocapture"]);
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("AWS_") || upper.ends_with("_PROXY") {
                c.env_remove(name);
            }
        }
        c.env(CHILD, "1").envs(vars.iter().copied());
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    // Half of them is an error; with none, the search would go on beyond this test.
    let out = child(&[("AWS_ACCESS_KEY_ID", "AKID")]);
    let expected = "AWS_ACCESS_KEY_ID is set, but AWS_SECRET_ACCESS_KEY is not";
    assert!(out.contains(expected), "{out}");
    assert!(
        out.contains(&format!("{:?}", RemoteErrorKind::Denied)),
        "{out}"
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let head = read_head(&stream);
        // Closed after this, so the retries are refused.
        drop(listener);
        let _ = stream.write_all(b"HTTP/1.1 403 X\r\nContent-Length: 0\r\n\r\n");
        head
    });
    child(&[
        ("AWS_ACCESS_KEY_ID", "AKID"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
        ("AWS_REGION", "eu-west-1"),
        ("HTTPS_PROXY", &proxy),
    ]);
    let head = seen.join().unwrap();
    let target = "CONNECT bucket.s3.eu-west-1.amazonaws.com:443 ";
    assert!(head[0].starts_with(target), "{head:?}");
}
