//! Running `aws configure export-credentials`, which knows the logins (`aws sso login`,
//! `aws login`), profiles and assumed roles of the AWS CLI:
//! <https://docs.aws.amazon.com/cli/latest/reference/configure/export-credentials.html>

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How much of an error message is shown.
const MAX_MESSAGE: usize = 600;

pub(super) enum Failure {
    /// This version does not have the command.
    TooOld,
    Other(String),
}

/// The AWS CLI in the directories of `path` (a `PATH`). Searched here, because Windows
/// itself would also look in the current directory, where anyone may have put an `aws`.
/// For the same reason, relative entries do not count.
pub(super) fn find(path: &str) -> Option<PathBuf> {
    // `aws.cmd` is what pip installs.
    let names: &[&str] = if cfg!(windows) {
        &["aws.exe", "aws.cmd"]
    } else {
        &["aws"]
    };
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|file| is_executable(file))
}

fn is_executable(file: &Path) -> bool {
    #[cfg(unix)]
    let allowed = |m: &std::fs::Metadata| {
        std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
    };
    #[cfg(not(unix))]
    let allowed = |_: &std::fs::Metadata| true;
    std::fs::metadata(file).is_ok_and(|m| m.is_file() && allowed(&m))
}

/// The credentials as JSON.
pub(super) fn export_credentials(aws: &Path, timeout: Duration) -> Result<String, Failure> {
    let mut command = Command::new(aws);
    command
        .args(["configure", "export-credentials", "--format", "process"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
        // `aws.cmd` starts `python`, and `cmd` too looks in the current directory first.
        command.env("NoDefaultCurrentDirectoryInExePath", "1");
    }
    // A group of its own, so that `kill` reaches what it starts.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);

    let start = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|e| Failure::Other(format!("cannot start: {e}")))?;
    let stdout = read(child.stdout.take());
    let stderr = read(child.stderr.take());
    let left = || timeout.saturating_sub(start.elapsed());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if !left().is_zero() => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    // Something it started and left behind can hold the pipes open.
    let output = status.and_then(|s| {
        let stdout = stdout.recv_timeout(left()).ok()?;
        Some((s, stdout, stderr.recv_timeout(left()).ok()?))
    });
    let Some((status, stdout, stderr)) = output else {
        kill(&mut child);
        return Err(Failure::Other(format!("no answer within {timeout:?}")));
    };
    if status.success() {
        return Ok(stdout);
    }
    // Every version says it so ("Invalid choice", "Found invalid choice").
    if stderr.to_ascii_lowercase().contains("invalid choice") {
        return Err(Failure::TooOld);
    }
    // What to do (log in again) is in the message. Standard output is never shown.
    let message = redact(&stderr);
    Err(Failure::Other(if message.is_empty() {
        format!("failed ({status})")
    } else {
        message
    }))
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Reads to the end in a thread, so that a full pipe does not stop the process.
fn read(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // What came before a failure may still say something.
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

/// Ends the process and those it started.
fn kill(child: &mut Child) {
    // The std library can only end the process itself. The id is still its own, since it
    // has not been waited for, or its group is alive.
    let id = child.id();
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut c = Command::new(Path::new(&root).join(r"System32\taskkill.exe"));
        c.args(["/T", "/F", "/PID", &id.to_string()]);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &format!("kill -9 -{id}")]);
        c
    };
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// `text` in one line, without what could be a secret: the CLI may repeat the output of a
/// program that a profile runs. Secret keys (40 characters) and tokens are long runs of
/// Base64 or similar, which words and most paths and host names are not.
fn redact(text: &str) -> String {
    let secret = |c: char| c.is_ascii_alphanumeric() || "+/=_-%".contains(c);
    let mut out = String::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let run = rest.find(|c| !secret(c)).unwrap_or(rest.len());
        let (word, tail) = rest.split_at(run);
        out += if word.len() >= 32 { "***" } else { word };
        let mut chars = tail.chars();
        if let Some(c) = chars.next() {
            if !c.is_whitespace() {
                out.push(c);
            } else if !out.ends_with(' ') {
                out.push(' ');
            }
        }
        rest = chars.as_str();
    }
    // The end of a long text has the error itself.
    let skip = out.chars().count().saturating_sub(MAX_MESSAGE);
    out.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_runs_are_not_shown() {
        for (text, shown) in [
            (
                "\naws: [ERROR]: Unable to retrieve credentials:\r\n  Run 'aws sso login --profile my-dev'.\n",
                "aws: [ERROR]: Unable to retrieve credentials: Run 'aws sso login --profile my-dev'.",
            ),
            (
                r#"got {"SecretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}"#,
                r#"got {"SecretAccessKey": "***"}"#,
            ),
            ("日本語 のエラー", "日本語 のエラー"),
            ("", ""),
        ] {
            assert_eq!(redact(text), shown);
        }
        assert_eq!(redact(&"ab ".repeat(1000)).chars().count(), MAX_MESSAGE);
    }

    /// Any `aws` in the current directory would be found by a relative entry.
    #[test]
    fn only_absolute_directories_are_searched() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let name = if cfg!(windows) { "aws.cmd" } else { "aws" };
        let file = tmp.path().join(name);
        std::fs::write(&file, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                find(&path([&std::path::absolute(tmp.path()).unwrap()])),
                None
            );
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let relative = Path::new(tmp.path().file_name().unwrap());
        assert!(relative.join(name).exists());
        let absolute = std::path::absolute(relative).unwrap();
        for p in [relative, Path::new("."), Path::new("")] {
            assert_eq!(find(&path([p])), None, "{p:?}");
        }
        let missing = absolute.join("missing");
        let found = find(&path([relative, Path::new(""), &missing, &absolute]));
        assert_eq!(found, Some(absolute.join(name)));
    }

    fn path<const N: usize>(dirs: [&Path; N]) -> String {
        std::env::join_paths(dirs).unwrap().into_string().unwrap()
    }
}
