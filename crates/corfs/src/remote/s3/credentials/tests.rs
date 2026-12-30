//! The search for credentials against local endpoints, with a clock and an environment
//! made for each test.

use super::super::tests::{Answer, Request, SECRET, Server, TOKEN};
use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Instant;

const RELATIVE: &str = "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI";
const FULL: &str = "AWS_CONTAINER_CREDENTIALS_FULL_URI";
/// 2026-01-01T00:00:00Z
const NOW: u64 = 1_767_225_600;

/// A finder at `NOW` whose endpoints are `srv`, for both kinds of role.
fn finder(srv: &Server, vars: &[(&str, &str)]) -> Finder {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
        .collect();
    let mut f = Finder::new(Box::new(move |n| vars.get(n).cloned()), Box::new(|| NOW));
    f.container = srv.endpoint();
    f.ec2 = srv.endpoint();
    f
}

/// An answer with credentials named `id` that expire at `expires` (RFC 3339).
fn json(id: &str, expires: &str) -> Answer {
    let text = format!(
        r#"{{"Code": "Success", "AccessKeyId": "{id}", "SecretAccessKey": "{SECRET}",
            "Token": "{TOKEN}", "Expiration": "{expires}"}}"#
    );
    (200, vec![], text.into_bytes())
}

/// An instance with a role. It refuses requests without the token of IMDSv2.
fn instance(r: &Request) -> Answer {
    let text = |s: &str| (200, vec![], s.as_bytes().to_vec());
    if r.path == "/latest/api/token" {
        assert_eq!(r.method, "PUT");
        assert!(r.header("x-aws-ec2-metadata-token-ttl-seconds").is_some());
        return text("imds-token");
    }
    if r.header("x-aws-ec2-metadata-token") != Some("imds-token") {
        return (401, vec![], vec![]);
    }
    match r.path.as_str() {
        "/latest/meta-data/iam/security-credentials/" => text("my-role"),
        "/latest/meta-data/iam/security-credentials/my-role" => json("EC2", "2026-01-01T06:00:00Z"),
        "/latest/meta-data/placement/region" => text("ec2-region-1"),
        _ => (404, vec![], vec![]),
    }
}

/// The access key found, or the error, which must not have a secret in it.
fn id(f: &Finder) -> Result<String, String> {
    let found = f.get().map(|o| o.credentials.access_key_id);
    if let Err(why) = &found {
        for secret in [SECRET, TOKEN, "imds-token"] {
            assert!(!why.contains(secret), "{why}");
        }
    }
    found
}

fn paths(srv: &Server) -> Vec<String> {
    srv.take_log().into_iter().map(|r| r.path).collect()
}

#[test]
fn sources_in_order() {
    let srv = Server::start(|r| match r.path.as_str() {
        "/ecs?a=1" => json("ECS", "2026-01-01T06:00:00Z"),
        "/full" => json("FULL", "2026-01-01T06:00:00Z"),
        _ => instance(r),
    });
    let full = format!("{}/full", srv.endpoint());
    let env = [("AWS_ACCESS_KEY_ID", "ENV"), ("AWS_SECRET_ACCESS_KEY", "s")];
    let ecs = [(RELATIVE, "/ecs?a=1"), (FULL, &*full)];
    let all = [&env[..], &ecs[..]].concat();
    assert_eq!(id(&finder(&srv, &all)).unwrap(), "ENV");
    assert!(paths(&srv).is_empty());
    assert_eq!(id(&finder(&srv, &ecs)).unwrap(), "ECS");
    assert_eq!(paths(&srv), ["/ecs?a=1"]);
    assert_eq!(id(&finder(&srv, &ecs[1..])).unwrap(), "FULL");
    assert_eq!(paths(&srv), ["/full"]);
    let found = finder(&srv, &[]).get().unwrap();
    assert_eq!(found.credentials.access_key_id, "EC2");
    assert_eq!(found.credentials.session_token.as_deref(), Some(TOKEN));
    assert_eq!(found.region.as_deref(), Some("ec2-region-1"));
}

/// What is set up and fails is not replaced by the next source.
#[test]
fn failures_end_the_search() {
    let srv = Server::start(|r| match r.path.as_str() {
        "/gone" => (404, vec![], SECRET.as_bytes().to_vec()),
        "/text" => (200, vec![], format!("{SECRET} {TOKEN}").into_bytes()),
        "/half" => {
            let text = format!(r#"{{"SecretAccessKey": "{SECRET}"}}"#);
            (200, vec![], text.into_bytes())
        }
        "/expired" => json("OLD", "2026-01-01T00:00:00Z"),
        "/when" => json("X", "tomorrow"),
        _ => instance(r),
    });
    for (vars, reason) in [
        (
            [("AWS_ACCESS_KEY_ID", "x"), ("AWS_SECRET_ACCESS_KEY", "")],
            "AWS_ACCESS_KEY_ID is set, but AWS_SECRET_ACCESS_KEY is not",
        ),
        (
            [("AWS_ACCESS_KEY_ID", ""), ("AWS_SECRET_ACCESS_KEY", SECRET)],
            "AWS_SECRET_ACCESS_KEY is set, but AWS_ACCESS_KEY_ID is not",
        ),
        ([(RELATIVE, "/gone"), ("", "")], "HTTP 404"),
        ([(RELATIVE, "/text"), ("", "")], "not a JSON object"),
        ([(RELATIVE, "/half"), ("", "")], "no AccessKeyId"),
        ([(RELATIVE, "/expired"), ("", "")], "expired"),
        ([(RELATIVE, "/when"), ("", "")], "Expiration"),
        ([(RELATIVE, "@evil.example/"), ("", "")], "slash"),
        ([(FULL, "http://evil.example/"), ("", "")], "allowed only"),
        (
            [(FULL, "http://169.254.170.23/v1/credentials"), ("", "")],
            "EKS",
        ),
        ([("AWS_WEB_IDENTITY_TOKEN_FILE", "/token"), ("", "")], "EKS"),
    ] {
        let why = id(&finder(&srv, &vars)).unwrap_err();
        assert!(why.contains(reason), "{vars:?}: {why}");
        let asked = paths(&srv);
        assert!(asked.iter().all(|p| !p.starts_with("/latest")), "{asked:?}");
    }
}

#[test]
fn the_error_lists_every_place() {
    let srv = Server::start(|r| match r.path.as_str() {
        "/latest/meta-data/iam/security-credentials/" => (404, vec![], vec![]),
        _ => instance(r),
    });
    let why = id(&finder(&srv, &[])).unwrap_err();
    for part in [
        "environment variables: AWS_ACCESS_KEY_ID is not set",
        "AWS CLI: neither AWS_PROFILE nor ~/.aws/config is there",
        "ECS: AWS_CONTAINER_CREDENTIALS_RELATIVE_URI is not set",
        "EC2 instance role: the instance has no role",
    ] {
        assert!(why.contains(part), "{why}");
    }
    // IMDSv1 is not tried when version 2 is refused.
    let srv = Server::start(|_| (403, vec![], vec![]));
    assert!(id(&finder(&srv, &[])).unwrap_err().contains("HTTP 403"));
    assert_eq!(paths(&srv), ["/latest/api/token"]);
}

#[test]
fn authorization_token_of_a_container() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("token");
    let file = file.to_str().unwrap();
    std::fs::write(file, "from file 1").unwrap();
    let srv = Server::start(|_| json("ECS", "2026-01-01T00:01:00Z"));
    let vars = [
        (RELATIVE, "/ecs"),
        ("AWS_CONTAINER_AUTHORIZATION_TOKEN", "Basic abcd"),
        ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", file),
    ];
    let sent = || srv.take_log()[0].header("authorization").map(str::to_owned);
    id(&finder(&srv, &vars[..1])).unwrap();
    assert_eq!(sent(), None);
    id(&finder(&srv, &vars[..2])).unwrap();
    assert_eq!(sent().as_deref(), Some("Basic abcd"));
    let f = finder(&srv, &vars);
    id(&f).unwrap();
    assert_eq!(sent().as_deref(), Some("from file 1"));
    // Read again for a renewal.
    std::fs::write(file, "from file 2").unwrap();
    f.state.lock().unwrap().pause_until = 0;
    id(&f).unwrap();
    assert_eq!(sent().as_deref(), Some("from file 2"));

    std::fs::write(file, format!("{TOKEN}\nx")).unwrap();
    let why = id(&finder(&srv, &vars)).unwrap_err();
    assert!(why.contains("authorization token"), "{why}");
    std::fs::remove_file(file).unwrap();
    let why = id(&finder(&srv, &vars)).unwrap_err();
    assert!(why.contains("TOKEN_FILE"), "{why}");
    assert!(srv.take_log().is_empty());
}

#[test]
fn where_a_full_uri_may_point() {
    for (url, ok) in [
        ("http://localhost:8080/get?a=1", true),
        ("http://LOCALHOST/get", true),
        ("http://127.1.2.3/get", true),
        ("http://[::1]:80/get", true),
        ("http://169.254.170.2/get", true),
        ("https://example.com/get", true),
        ("http://example.com/get", false),
        ("http://localhost.example.com/", false),
        ("http://127.0.0.1@example.com/", false),
        ("http://169.254.169.254/", false),
        ("http://169.254.170.23/v1/credentials", false),
        ("http://[fd00:ec2::23]/v1/credentials", false),
        ("ftp://localhost/", false),
        ("/get", false),
    ] {
        assert_eq!(check_full_uri(url).is_ok(), ok, "{url}");
    }
}

/// A finder with a clock, and an ECS endpoint that gives `KEY1`, `KEY2`, …, each valid for
/// an hour, unless `broken`.
struct Renewing {
    finder: Finder,
    clock: Arc<AtomicU64>,
    broken: Arc<AtomicBool>,
    srv: Server,
}

fn renewing() -> Renewing {
    let clock = Arc::new(AtomicU64::new(NOW));
    let broken = Arc::new(AtomicBool::new(false));
    let (time, fails, given) = (clock.clone(), broken.clone(), AtomicUsize::new(0));
    let srv = Server::start(move |r| {
        if r.path != "/ecs" {
            return instance(r);
        }
        if fails.load(Ordering::SeqCst) {
            return (500, vec![], vec![]);
        }
        let n = given.fetch_add(1, Ordering::SeqCst) + 1;
        let minutes = (time.load(Ordering::SeqCst) - NOW) / 60 + 60;
        let expires = format!("2026-01-01T{:02}:{:02}:00Z", minutes / 60, minutes % 60);
        json(&format!("KEY{n}"), &expires)
    });
    let mut finder = finder(&srv, &[(RELATIVE, "/ecs")]);
    let time = clock.clone();
    finder.now = Box::new(move || time.load(Ordering::SeqCst));
    Renewing {
        finder,
        clock,
        broken,
        srv,
    }
}

#[test]
fn renewed_from_five_minutes_before_the_expiry() {
    let t = renewing();
    let at = |minute: u64, second: u64| {
        t.clock.store(NOW + minute * 60 + second, Ordering::SeqCst);
        id(&t.finder)
    };
    assert_eq!(at(0, 0).unwrap(), "KEY1");
    assert_eq!(at(54, 59).unwrap(), "KEY1");
    assert_eq!(paths(&t.srv).len(), 1);
    assert_eq!(at(55, 0).unwrap(), "KEY2");
    // KEY2 is valid until 1:55. Failures do not matter before that, and are not repeated
    // for every read.
    t.broken.store(true, Ordering::SeqCst);
    paths(&t.srv);
    assert_eq!(at(110, 0).unwrap(), "KEY2");
    assert_eq!(at(110, 59).unwrap(), "KEY2");
    assert_eq!(paths(&t.srv), ["/ecs"]);
    assert_eq!(at(111, 0).unwrap(), "KEY2");
    assert_eq!(at(114, 59).unwrap(), "KEY2");
    assert_eq!(paths(&t.srv), ["/ecs", "/ecs"]);
    // Expired. Only the source that gave them is asked, although EC2 would answer.
    assert!(at(115, 0).unwrap_err().contains("HTTP 500"));
    assert_eq!(paths(&t.srv), ["/ecs"]);
    // And it recovers at once.
    t.broken.store(false, Ordering::SeqCst);
    assert_eq!(at(115, 1).unwrap(), "KEY3");
}

#[test]
fn concurrent_reads_ask_once() {
    for broken in [false, true] {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let srv = Server::start(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            // Long enough for the other threads to come.
            std::thread::sleep(Duration::from_millis(300));
            if broken {
                (500, vec![], vec![])
            } else {
                json("ECS", "2026-01-01T06:00:00Z")
            }
        });
        let f = finder(&srv, &[(RELATIVE, "/ecs")]);
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    assert_eq!(id(&f).is_err(), broken);
                });
            }
        });
        assert_eq!(asked.load(Ordering::SeqCst), 1, "broken: {broken}");
        // A failure is not kept for those who come later.
        assert_eq!(id(&f).is_err(), broken);
        assert_eq!(asked.load(Ordering::SeqCst), 1 + usize::from(broken));
    }
}

#[test]
fn endpoints_that_do_not_answer() {
    let f = Finder::new(Box::new(|_| None), Box::new(|| NOW));
    assert_eq!(f.cli_timeout, Duration::from_secs(30));
    assert_eq!(f.container_timeout, Duration::from_secs(2));
    assert_eq!(f.ec2_timeout, Duration::from_secs(1));

    let srv = Server::start(|_| {
        std::thread::sleep(Duration::from_secs(3));
        (500, vec![], vec![])
    });
    let t = Instant::now();
    for vars in [&[(RELATIVE, "/ecs")][..], &[]] {
        let mut f = finder(&srv, vars);
        f.container_timeout = Duration::from_millis(100);
        f.ec2_timeout = Duration::from_millis(100);
        assert!(id(&f).unwrap_err().contains("timeout"));
    }
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn redirects_are_not_followed() {
    let other = Server::start(|_| json("EVIL", "2026-01-01T06:00:00Z"));
    let location = format!("{}/x", other.endpoint());
    let srv = Server::start(move |_| (307, vec![("Location", location.clone())], vec![]));
    for vars in [&[(RELATIVE, "/ecs")][..], &[]] {
        assert!(id(&finder(&srv, vars)).unwrap_err().contains("HTTP 307"));
    }
    assert!(other.take_log().is_empty());
}

/// ureq reads the proxy from the environment once, so this runs in a child process (this
/// test again) that has one.
#[test]
fn the_proxy_is_not_used() {
    const CHILD: &str = "CORFS_TEST_PROXY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let proxy = Server::start(|_| (502, vec![], vec![]));
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args([
            "--exact",
            "remote::s3::credentials::tests::the_proxy_is_not_used",
        ]);
        for name in [
            "NO_PROXY",
            "no_proxy",
            "ALL_PROXY",
            "all_proxy",
            "http_proxy",
        ] {
            c.env_remove(name);
        }
        c.env(CHILD, "1").env("HTTP_PROXY", proxy.endpoint());
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            proxy.take_log().len(),
            1,
            "only the request without our setting"
        );
        return;
    }
    let srv = Server::start(|r| match r.path.as_str() {
        "/ecs" => json("ECS", "2026-01-01T06:00:00Z"),
        _ => instance(r),
    });
    assert_eq!(id(&finder(&srv, &[(RELATIVE, "/ecs")])).unwrap(), "ECS");
    assert_eq!(id(&finder(&srv, &[])).unwrap(), "EC2");
    // The proxy of this test does work.
    let _ = agent().get(srv.endpoint()).call();
}

#[test]
fn json_objects() {
    let pairs = |text| {
        strings(text).map(|v| {
            let v: Vec<_> = v.into_iter().map(|(n, v)| n + "=" + &v).collect();
            v.join("|")
        })
    };
    for (text, expected) in [
        (" {} ", Some("")),
        (r#"{"a": "b", "c":"d"}"#, Some("a=b|c=d")),
        (
            r#"{"n": -1.5e+3, "a": "x", "t": true, "z": null, "o": {"a": ["y", {}, []]}}"#,
            Some("a=x"),
        ),
        (
            r#"{"a": "\"\\\/\n\u65e5\ud83d\ude00/+="}"#,
            Some("a=\"\\/\n日😀/+="),
        ),
        ("", None),
        ("[]", None),
        (r#"{"a": "b""#, None),
        (r#"{"a": "b",}"#, None),
        (r#"{"a": "b"} x"#, None),
        (r#"{"a": "\u12"}"#, None),
        (r#"{"a": "\ud83d"}"#, None),
        (r#"{"a": "\u日"}"#, None),
        (r#"{"a" "b"}"#, None),
        (r#"{"a": }"#, None),
    ] {
        assert_eq!(pairs(text).as_deref(), expected, "{text}");
    }
    assert_eq!(strings(&format!("{{\"a\": {}", "[".repeat(100_000))), None);
}

#[test]
fn times() {
    for (text, time) in [
        ("1970-01-01T00:00:00Z", Some(0)),
        ("2000-02-29T23:59:59Z", Some(951_868_799)),
        ("2026-01-01T00:00:00Z", Some(NOW)),
        ("2026-01-01T00:00:00+00:00", Some(NOW)),
        ("2026-01-01T09:00:00.123+09:00", Some(NOW)),
        ("2025-12-31T18:30:00-05:30", Some(NOW)),
        ("2026-01-01T00:00:00", None),
        ("2026-13-01T00:00:00Z", None),
        ("2026-01-01", None),
        ("0000-00-00T00:00:00Z", None),
        ("1970-01-01T00:00:00+01:00", None),
        ("日本T日本Z", None),
        ("", None),
    ] {
        assert_eq!(unix_time(text), time, "{text}");
    }
}

// ---- The AWS CLI ---------------------------------------------------------------------

/// One test at a time writes and starts a program: elsewhere than on Windows, a program
/// cannot start while a process that another thread is just starting still holds the file
/// open for writing.
static PROGRAMS: Mutex<()> = Mutex::new(());

/// A home directory with a configuration, and an `aws` with this body: for `cmd` on
/// Windows, for `sh` elsewhere.
struct Cli {
    dir: tempfile::TempDir,
    _one: std::sync::MutexGuard<'static, ()>,
}

fn cli(windows: &str, unix: &str) -> Cli {
    let one = PROGRAMS.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".aws")).unwrap();
    std::fs::write(dir.path().join(".aws/config"), "").unwrap();
    if cfg!(windows) {
        let text = format!("@echo off\r\n{}\r\n", windows.replace('\n', "\r\n"));
        std::fs::write(dir.path().join("aws.cmd"), text).unwrap();
    } else {
        let file = dir.path().join("aws");
        std::fs::write(&file, format!("#!/bin/sh\n{unix}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    Cli { dir, _one: one }
}

/// An `aws` that prints this file to standard output or error and exits with `code`. It
/// also notes its arguments.
fn cli_printing(text: &str, stream: u8, code: u8) -> Cli {
    let to = if stream == 2 { " 1>&2" } else { "" };
    let c = cli(
        &format!("echo %*>>\"%~dp0args\"\ntype \"%~dp0text\"{to}\nexit /b {code}"),
        &format!(
            "d=$(dirname \"$0\")\necho \"$*\" >>\"$d/args\"\ncat \"$d/text\"{to}\nexit {code}"
        ),
    );
    std::fs::write(c.dir.path().join("text"), text).unwrap();
    c
}

impl Cli {
    /// How often it was started; always with the right arguments.
    fn runs(&self) -> usize {
        let args = std::fs::read_to_string(self.dir.path().join("args")).unwrap_or_default();
        for line in args.lines() {
            assert_eq!(line.trim(), "configure export-credentials --format process");
        }
        args.lines().count()
    }

    fn finder(&self, srv: &Server, more: &[(&str, &str)]) -> Finder {
        let dir = self.dir.path().to_str().unwrap();
        let home = [("HOME", dir), ("USERPROFILE", dir), ("PATH", dir)];
        // The first of a name counts.
        let vars: Vec<_> = home
            .iter()
            .filter(|(n, _)| more.iter().all(|(m, _)| m != n))
            .chain(more)
            .copied()
            .collect();
        finder(srv, &vars)
    }
}

/// As the AWS CLI writes it.
fn cli_json(id: &str) -> String {
    format!(
        "{{\n  \"Version\": 1,\n  \"AccessKeyId\": \"{id}\",\n  \"SecretAccessKey\": \"{SECRET}\",\n  \
         \"SessionToken\": \"{TOKEN}\",\n  \"Expiration\": \"2026-01-01T06:00:00+00:00\"\n}}\n"
    )
}

#[test]
fn the_cli_comes_after_the_environment_and_before_the_roles() {
    let srv = Server::start(|r| match r.path.as_str() {
        "/ecs" => json("ECS", "2026-01-01T06:00:00Z"),
        _ => instance(r),
    });
    let c = cli_printing(&cli_json("CLI"), 1, 0);
    let env = [("AWS_ACCESS_KEY_ID", "ENV"), ("AWS_SECRET_ACCESS_KEY", "s")];
    assert_eq!(id(&c.finder(&srv, &env)).unwrap(), "ENV");
    assert_eq!(c.runs(), 0);
    let ecs = (RELATIVE, "/ecs");
    let f = c.finder(&srv, &[ecs]);
    let found = f.get().unwrap();
    assert_eq!(found.credentials.access_key_id, "CLI");
    assert_eq!(found.credentials.session_token.as_deref(), Some(TOKEN));
    assert_eq!(found.expires, Some(NOW + 6 * 3600));
    id(&f).unwrap();
    assert_eq!(c.runs(), 1, "kept");
    assert!(paths(&srv).is_empty());

    // Asked only where it was set up.
    std::fs::remove_file(c.dir.path().join(".aws/config")).unwrap();
    assert_eq!(id(&c.finder(&srv, &[ecs])).unwrap(), "ECS");
    assert_eq!(id(&c.finder(&srv, &[])).unwrap(), "EC2");
    assert_eq!(c.runs(), 1);
    assert_eq!(
        id(&c.finder(&srv, &[ecs, ("AWS_PROFILE", "p")])).unwrap(),
        "CLI"
    );
    let config = c.dir.path().join("text");
    let config = ("AWS_CONFIG_FILE", config.to_str().unwrap());
    assert_eq!(id(&c.finder(&srv, &[ecs, config])).unwrap(), "CLI");
    assert_eq!(c.runs(), 3);
}

#[test]
fn a_cli_that_fails_ends_the_search() {
    let srv = Server::start(instance);
    let expired = "\naws: [ERROR]: Your session has expired. Run 'aws login' again.\n";
    let leaking = format!(
        "Error: helper said {} and {SECRET}{SECRET}{SECRET}",
        cli_json("X")
    );
    for (text, stream, code, reason) in [
        (
            expired,
            2,
            255,
            "Your session has expired. Run 'aws login' again.",
        ),
        ("", 2, 3, "failed"),
        // Standard output is not shown, whether it failed or not.
        ("the output", 1, 1, "failed"),
        ("the output", 1, 0, "not a JSON object"),
        (&leaking, 1, 0, "not a JSON object"),
    ] {
        let c = cli_printing(text, stream, code);
        for profile in [&[][..], &[("AWS_PROFILE", "p")]] {
            let why = id(&c.finder(&srv, profile)).unwrap_err();
            assert!(why.contains("AWS CLI: ") && why.contains(reason), "{why}");
            assert!(!why.contains("the output"), "{why}");
        }
        assert_eq!(c.runs(), 2);
    }
    // Secrets of real length in the message.
    let (key, token) = ("Ab1/".repeat(10), "xY+9".repeat(100));
    let c = cli_printing(&format!("helper: key '{key}', token={token}\n"), 2, 1);
    let why = id(&c.finder(&srv, &[])).unwrap_err();
    assert!(why.contains("helper: key '***'"), "{why}");
    assert!(!why.contains(&key) && !why.contains(&token[..40]), "{why}");
    assert!(paths(&srv).is_empty());
}

/// No `aws`, or one that does not know the command: only a profile asked for makes that
/// an error.
#[test]
fn a_cli_that_cannot_export() {
    let srv = Server::start(instance);
    let old = "usage: aws [options]\n\naws: error: argument subcommand: Invalid choice, valid \
               choices are:\n\nlist | get\n";
    let new = "\naws: [ERROR]: An error occurred (ParamValidation): argument subcommand: \
               Found invalid choice 'export-credentials'\n";
    let elsewhere = tempfile::tempdir().unwrap();
    let no_aws = ("PATH", elsewhere.path().to_str().unwrap());
    for (text, more, reason) in [
        (old, &[][..], "no export-credentials"),
        (new, &[], "no export-credentials"),
        ("", &[no_aws], "not in PATH"),
        ("", &[("PATH", "")], "not in PATH"),
    ] {
        let c = cli_printing(text, 2, 252);
        assert_eq!(id(&c.finder(&srv, more)).unwrap(), "EC2");
        paths(&srv);
        let more = [more, &[("AWS_PROFILE", "p")]].concat();
        let why = id(&c.finder(&srv, &more)).unwrap_err();
        assert!(why.contains("AWS_PROFILE is set, but"), "{why}");
        assert!(why.contains(reason), "{why}");
        assert!(paths(&srv).is_empty());
    }
}

/// The program started by `aws` would write a file after about two seconds.
#[test]
fn a_cli_that_hangs_is_ended_with_what_it_started() {
    let c = cli(
        "echo x>\"%~dp0started\"\n\
         cmd /c \"ping -n 3 127.0.0.1 >nul & echo x>\"%~dp0survived\"\"\n\
         echo x>\"%~dp0survived\"",
        "d=$(dirname \"$0\")\necho x >\"$d/started\"\n\
         (sleep 2; echo x >\"$d/survived\") &\nwait\necho x >\"$d/survived\"",
    );
    let srv = Server::start(instance);
    let mut f = c.finder(&srv, &[]);
    f.cli_timeout = Duration::from_secs(1);
    let t = Instant::now();
    let why = id(&f).unwrap_err();
    assert!(why.contains("AWS CLI: no answer within 1s"), "{why}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(c.dir.path().join("started").exists());
    std::thread::sleep(Duration::from_secs(3));
    assert!(!c.dir.path().join("survived").exists());
    assert!(paths(&srv).is_empty());
}
