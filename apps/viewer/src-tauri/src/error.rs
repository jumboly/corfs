//! Errors as the UI sees them: a stable `kind` it can map to its own (translatable)
//! text, plus the technical detail. User-visible wording lives in the frontend only.

use corfs::remote::RemoteErrorKind;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    NotADirectory,
    NotAFile,
    InvalidPath,
    /// The file is not a CORFS archive, or it is damaged.
    Corrupt,
    /// The archive file changed on disk after it was opened; it has been closed.
    Changed,
    UnknownArchive,
    /// A long operation was stopped by the user (`corfs::Error::is_cancelled`). Not a
    /// failure to report as one.
    Cancelled,
    /// A task of the same kind is already running (`tasks` module: one at a time).
    Busy,
    /// The destination already exists; nothing is overwritten.
    Exists,
    /// Not an `http://` / `https://` URL the viewer can open (`remote::normalize`).
    InvalidUrl,
    /// The operation reads the whole archive, which a remote archive cannot offer
    /// (verify, extract, search).
    NotForRemote,
    // A remote request failed (`remote_kind`). An archive replaced on the server
    // is `Changed`.
    /// 404 / 410.
    HttpNotFound,
    /// 401 / 403: the viewer sends no credentials.
    HttpDenied,
    /// The server answered a Range request with the whole object.
    HttpNoRange,
    HttpTimeout,
    /// No connection: unknown host, refused, unreachable.
    HttpUnreachable,
    /// Any other HTTP failure (5xx after retries, a malformed response).
    Http,
    Io,
    /// A bug (e.g. a caught panic). Reported instead of taking the app down.
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        AppError {
            kind,
            message: message.into(),
        }
    }
}

impl From<corfs::Error> for AppError {
    fn from(e: corfs::Error) -> Self {
        use corfs::FormatError as F;
        // Checked first: a cancellation travels as an `Io` error (corfs keeps `Error`
        // source-compatible that way).
        if e.is_cancelled() {
            return AppError::new(ErrorKind::Cancelled, e.to_string());
        }
        // The wildcard is unreachable today. It is there so that a new variant in the
        // library (whose enum is not `non_exhaustive`) still builds here, shown as an
        // I/O failure, instead of breaking the app.
        #[allow(unreachable_patterns)]
        let kind = match &e {
            corfs::Error::Remote { kind, .. } => remote_kind(*kind),
            corfs::Error::Io(_) => ErrorKind::Io,
            corfs::Error::Format(F::InvalidPath(_)) | corfs::Error::InvalidInput(_) => {
                ErrorKind::InvalidPath
            }
            corfs::Error::Format(_) | corfs::Error::Corrupt { .. } => ErrorKind::Corrupt,
            corfs::Error::Unsupported(_) => ErrorKind::NotForRemote,
            _ => ErrorKind::Io,
        };
        AppError::new(kind, e.to_string())
    }
}

fn remote_kind(kind: RemoteErrorKind) -> ErrorKind {
    match kind {
        RemoteErrorKind::NotFound => ErrorKind::HttpNotFound,
        RemoteErrorKind::Denied => ErrorKind::HttpDenied,
        RemoteErrorKind::NoRange => ErrorKind::HttpNoRange,
        RemoteErrorKind::Changed => ErrorKind::Changed,
        RemoteErrorKind::Timeout => ErrorKind::HttpTimeout,
        RemoteErrorKind::Unreachable => ErrorKind::HttpUnreachable,
        // `Other`, and kinds added to the library later.
        _ => ErrorKind::Http,
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::new(ErrorKind::Io, e.to_string())
    }
}

/// Runs `f`, turning a panic into an `Internal` error. A bug in one command (or one
/// protocol request) must not take the whole app down.
pub fn guard<T>(f: impl FnOnce() -> AppResult<T>) -> AppResult<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
        let what = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(AppError::new(ErrorKind::Internal, format!("panic: {what}")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_turns_a_panic_into_an_error() {
        let r: AppResult<()> = guard(|| panic!("boom"));
        let e = r.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Internal);
        assert!(e.message.contains("boom"));
    }

    #[test]
    fn format_errors_map_to_kinds() {
        let e: AppError = corfs::Error::Format(corfs::FormatError::BadMagic).into();
        assert_eq!(e.kind, ErrorKind::Corrupt);
        let e: AppError = corfs::Error::Format(corfs::FormatError::InvalidPath("x")).into();
        assert_eq!(e.kind, ErrorKind::InvalidPath);
        let e: AppError = corfs::Error::InvalidInput("bad".into()).into();
        assert_eq!(e.kind, ErrorKind::InvalidPath);
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let e: AppError = corfs::Error::Io(io).into();
        assert_eq!(e.kind, ErrorKind::Io);
        let e: AppError = corfs::Error::Corrupt {
            at: "a".into(),
            cause: corfs::FormatError::BadMagic,
        }
        .into();
        assert_eq!(e.kind, ErrorKind::Corrupt);
    }

    /// The message does not matter: here it always looks like a 404.
    #[test]
    fn remote_failures_map_by_kind() {
        for (remote, kind) in [
            (RemoteErrorKind::NotFound, ErrorKind::HttpNotFound),
            (RemoteErrorKind::Denied, ErrorKind::HttpDenied),
            (RemoteErrorKind::NoRange, ErrorKind::HttpNoRange),
            (RemoteErrorKind::Changed, ErrorKind::Changed),
            (RemoteErrorKind::Timeout, ErrorKind::HttpTimeout),
            (RemoteErrorKind::Unreachable, ErrorKind::HttpUnreachable),
            (RemoteErrorKind::Other, ErrorKind::Http),
        ] {
            let e: AppError = corfs::Error::Remote {
                kind: remote,
                message: "bytes 0-9: HTTP 404".into(),
            }
            .into();
            assert_eq!(e.kind, kind, "{remote:?}");
            assert_eq!(e.message, "remote read failed: bytes 0-9: HTTP 404");
        }
    }

    /// A real cancellation from the library (a progress callback that stops at once),
    /// not a hand-made error, so the test follows how corfs encodes it.
    #[test]
    fn cancellation_has_its_own_kind() {
        let dir = tempfile::tempdir().unwrap();
        let p = crate::testutil::pack(dir.path(), "a.corfs", &[("a.txt", b"aaaa")], false);
        let a = corfs::Archive::open_mapped(&p).unwrap();
        let err = a
            .verify_with_progress(|_| std::ops::ControlFlow::Break(()))
            .unwrap_err();
        assert!(err.is_cancelled());
        let e: AppError = err.into();
        assert_eq!(e.kind, ErrorKind::Cancelled);
        // An ordinary I/O error is not a cancellation.
        let e: AppError = corfs::Error::Io(std::io::Error::other("x")).into();
        assert_eq!(e.kind, ErrorKind::Io);
    }
}
