//! `CORFS_VIEWER_SELF_TEST=1 corfs-viewer <archive>`: a smoke test of the parts that
//! only exist inside the real WebView (the `corfs:` scheme as WKWebView requests it,
//! the CSP, the IPC permissions). Once the page has loaded, a script is injected that
//! waits for the UI to list the archive, fetches a file through the scheme (ranged GET,
//! HEAD, a traversal attempt, an `<img>`), and reports back; the process prints the
//! verdict and exits with 0 (ok), 1 (mismatch) or 2 (timeout).
//!
//! Kept apart from the app: without the variable nothing here runs, and the report
//! command refuses to do anything.

use crate::Shared;
use crate::error::{AppError, AppResult, ErrorKind};
use corfs::Entry;
use serde_json::Value;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::http::{Request, Response};
use tauri::{AppHandle, Manager, Runtime, Webview};

const ENV: &str = "CORFS_VIEWER_SELF_TEST";
const TIMEOUT: Duration = Duration::from_secs(30);

pub fn requested() -> bool {
    std::env::var_os(ENV).is_some()
}

struct Expect {
    /// Hex of the first 16 bytes of the probed file, and its length.
    head: String,
    len: u64,
    has_image: bool,
}

static STARTED: AtomicBool = AtomicBool::new(false);
static EXPECT: Mutex<Option<Expect>> = Mutex::new(None);

fn fail_now<R: Runtime>(app: &AppHandle<R>, why: &str) {
    eprintln!("self-test: FAIL {why}");
    app.exit(1);
}

pub fn start<R: Runtime>(webview: &Webview<R>, archive: Option<&str>) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = webview.app_handle().clone();
    let watchdog = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(TIMEOUT);
        eprintln!("self-test: FAIL timeout after {TIMEOUT:?}");
        watchdog.exit(2);
    });
    let Some(path) = archive else {
        return fail_now(&app, "no archive path on the command line");
    };
    match script(&app, path) {
        Ok(js) => {
            if let Err(e) = webview.eval(js) {
                fail_now(&app, &format!("eval: {e}"));
            }
        }
        Err(e) => fail_now(&app, &format!("{e:?}")),
    }
}

/// Opens the archive (its own id, independent of the UI's), picks the first file and
/// the first PNG/JPEG, and builds the probe script.
fn script<R: Runtime>(app: &AppHandle<R>, path: &str) -> AppResult<String> {
    let shared = app.state::<Shared>();
    let (id, _) = shared.registry.open(std::path::Path::new(path))?;
    let archive = shared.registry.get(id)?.archive.clone();
    let mut entries = archive.entries();
    let (mut file, mut image) = (None, None);
    while let Some(e) = entries.next()? {
        if let Entry::File { path, data, .. } = e {
            let is_image = crate::preview::image_type(path).is_some();
            if file.is_none() && !data.is_empty() {
                let head: String = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
                file = Some((path.to_owned(), head, data.len() as u64));
            }
            if image.is_none() && is_image {
                image = Some(path.to_owned());
            }
            if file.is_some() && image.is_some() {
                break;
            }
        }
    }
    let (file, head, len) =
        file.ok_or_else(|| AppError::new(ErrorKind::NotFound, "no non-empty file"))?;
    *EXPECT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Expect {
        head,
        len,
        has_image: image.is_some(),
    });
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    Ok(format!(
        r#"(async () => {{
  const T = window.__TAURI_INTERNALS__;
  const out = {{}};
  try {{
    for (let i = 0; i < 100 && !document.querySelector('[data-testid="file-row"]'); i++)
      await new Promise(r => setTimeout(r, 100));
    out.rows = document.querySelectorAll('[data-testid="file-row"]').length;
    // Select the first listed file through the UI: its preview reads through the scheme.
    const row = document.querySelector('[data-testid="file-row"][data-kind="file"]');
    if (row) {{
      row.click();
      for (let i = 0; i < 50 && !document.querySelector('[data-testid="preview-body"], [data-testid="preview"] img'); i++)
        await new Promise(r => setTimeout(r, 100));
      const p = document.querySelector('[data-testid="preview"]');
      out.preview = p ? p.dataset.kind : null;
      const body = document.querySelector('[data-testid="preview-body"]');
      out.previewText = body ? body.textContent.slice(0, 40) : null;
    }} else out.preview = 'no file in the root';
    const url = T.convertFileSrc({id} + '/' + {file}, 'corfs');
    out.url = url;
    const r = await fetch(url, {{ headers: {{ Range: 'bytes=0-15' }} }});
    out.status = r.status;
    out.contentRange = r.headers.get('content-range');
    out.contentType = r.headers.get('content-type');
    out.nosniff = r.headers.get('x-content-type-options');
    out.head = Array.from(new Uint8Array(await r.arrayBuffer()), b => b.toString(16).padStart(2, '0')).join('');
    const h = await fetch(url, {{ method: 'HEAD' }});
    out.headStatus = h.status;
    const bad = await fetch(T.convertFileSrc({id} + '/../' + {file}, 'corfs'));
    out.traversal = bad.status;
    const img = {image};
    if (img) out.img = await new Promise(res => {{
      const i = new Image();
      i.onload = () => res(i.naturalWidth + 'x' + i.naturalHeight);
      i.onerror = () => res('error');
      i.src = T.convertFileSrc({id} + '/' + img, 'corfs');
    }});
  }} catch (e) {{ out.error = String(e); }}
  await T.invoke('self_test_report', {{ report: JSON.stringify(out) }});
}})();"#,
        file = q(&file),
        image = image.as_deref().map_or("null".into(), q),
    ))
}

#[tauri::command]
pub fn self_test_report(app: AppHandle, report: String) -> AppResult<()> {
    if !requested() {
        return Err(AppError::new(ErrorKind::NotFound, "not in self-test mode"));
    }
    eprintln!("self-test: report {report}");
    let r: Value = serde_json::from_str(&report).unwrap_or_default();
    let expect = EXPECT.lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(x) = expect else {
        fail_now(&app, "no expectation");
        return Ok(());
    };
    let shown = x.len.min(16);
    let checks = [
        ("UI listed rows", r["rows"].as_u64().is_some_and(|n| n > 0)),
        ("UI preview shown", r["preview"].is_string()),
        ("ranged GET is 206", r["status"] == 206),
        ("bytes match", r["head"] == x.head.as_str()),
        (
            "Content-Range",
            r["contentRange"] == format!("bytes 0-{}/{}", shown - 1, x.len).as_str(),
        ),
        ("nosniff", r["nosniff"] == "nosniff"),
        ("HEAD", r["headStatus"] == 206 || r["headStatus"] == 200),
        ("traversal refused", r["traversal"] == 400),
        (
            "image decoded",
            !x.has_image || r["img"].as_str().is_some_and(|s| s != "error"),
        ),
    ];
    let mut ok = true;
    for (name, pass) in checks {
        eprintln!("self-test: {} {name}", if pass { "pass" } else { "FAIL" });
        ok &= pass;
    }
    if ok {
        println!("ok");
        app.exit(0);
    } else {
        app.exit(1);
    }
    Ok(())
}

/// What the WebView actually sends, for the record.
pub fn log_request(req: &Request<Vec<u8>>, res: &Response<Vec<u8>>) {
    let h = |n: &str| {
        req.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
            .to_owned()
    };
    eprintln!(
        "self-test: scheme {} {} range={} origin={} -> {} {} ({} bytes)",
        req.method(),
        req.uri(),
        h("range"),
        h("origin"),
        res.status(),
        res.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-"),
        res.body().len()
    );
}
