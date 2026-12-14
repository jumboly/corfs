//! `CORFS_VIEWER_SELF_TEST=1 corfs-viewer <archive>`: a smoke test of the parts that
//! only exist inside the real WebView (the `corfs:` scheme as WKWebView requests it,
//! the CSP, the IPC permissions). Once the page has loaded, a script is injected that
//! waits for the UI to list the archive, fetches a file through the scheme (ranged GET,
//! HEAD, a traversal attempt, an `<img>`), and reports back; the process prints the
//! verdict and exits with 0 (ok), 1 (mismatch) or 2 (timeout).
//!
//! Stage 2a adds, still inside the WebView: the listing shows folders before files, the
//! UI opened the archive named on the command line, `TextDecoder` knows `shift_jis` and
//! `euc-jp`, a Shift_JIS text file (if the archive has one) is classified and decodes
//! cleanly, and settings survive a save/load round trip through IPC.
//!
//! Stage 2b adds the tools, driven through the real commands and task events (paths are
//! handed over by the test-only `self_test_pick` instead of native dialogs): pack a
//! generated tree, open the result, verify it, extract a subtree and compare it with the
//! source, search for a known name, cancel a deliberately slowed verify part way, and
//! check that a forged dialog token is refused.
//!
//! Stage 3a adds the archive on the command line again, by URL, from a local HTTP
//! server (`rangeserver`, 127.0.0.1 only, started here): it opens as a remote archive,
//! lists, serves a range through the `corfs:` scheme (fetched from the server by the
//! Rust side), counts requests, refuses verify and search, refuses a non-HTTP URL, and
//! a URL with a query string does not enter the recent list.
//!
//! Kept apart from the app: without the variable nothing here runs, and the report
//! command refuses to do anything. Settings and the recent list go to a throwaway
//! directory ([`config_dir`]), so a self-test never touches the user's own.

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
const TIMEOUT: Duration = Duration::from_secs(60);

pub fn requested() -> bool {
    std::env::var_os(ENV).is_some()
}

/// The config directory to use instead of the app's, in self-test mode.
pub fn config_dir() -> Option<std::path::PathBuf> {
    requested().then(|| {
        std::env::temp_dir().join(format!("corfs-viewer-self-test-{}", std::process::id()))
    })
}

fn cleanup() {
    if let Some(d) = config_dir() {
        let _ = std::fs::remove_dir_all(d);
    }
}

struct Expect {
    /// Hex of the first 16 bytes of the probed file, and its length.
    head: String,
    len: u64,
    has_image: bool,
    /// Root listing as the UI should show it: `d` per folder, then `f` per file.
    kinds: String,
    /// File name of the archive (the root breadcrumb).
    name: String,
    has_sjis: bool,
    /// The generated tree the tools work on (inside the throwaway config directory).
    work: std::path::PathBuf,
    tree_files: u64,
    /// The archive's URL on the local server (stage 3a), and the server.
    url: String,
    server: Option<crate::rangeserver::Server>,
}

/// Files of the tree the self-test packs: (path, contents). Many small files so that a
/// slowed verify takes long enough to be cancelled part way.
fn tree() -> Vec<(String, Vec<u8>)> {
    let mut v = vec![
        ("a/one.txt".to_owned(), b"one\n".to_vec()),
        (
            "a/b/two.bin".to_owned(),
            (0..=255u8).cycle().take(5000).collect(),
        ),
        ("a/b/c/empty".to_owned(), Vec::new()),
        (
            "\u{5730}\u{56f3}/\u{6771}\u{4eac}.txt".to_owned(),
            "\u{6771}\u{4eac}\n".as_bytes().to_vec(),
        ),
        (
            "needle-\u{30d5}\u{30a1}\u{30a4}\u{30eb}.dat".to_owned(),
            b"x".to_vec(),
        ),
    ];
    for i in 0..300 {
        v.push((format!("many/f{i:03}.txt"), format!("{i}").into_bytes()));
    }
    v
}

/// Whether `got` holds exactly the files of `want` with the same bytes (recursively).
fn same_tree(want: &std::path::Path, got: &std::path::Path) -> bool {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut Vec<(String, Vec<u8>)>,
    ) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !walk(root, &p, out) {
                    return false;
                }
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, std::fs::read(&p).unwrap_or_default()));
            }
        }
        true
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    if !walk(want, want, &mut a) || !walk(got, got, &mut b) {
        return false;
    }
    a.sort();
    b.sort();
    !a.is_empty() && a == b
}

static STARTED: AtomicBool = AtomicBool::new(false);
static EXPECT: Mutex<Option<Expect>> = Mutex::new(None);

fn fail_now<R: Runtime>(app: &AppHandle<R>, why: &str) {
    cleanup();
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
        cleanup();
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
    let (id, _) = shared.registry.open(std::path::Path::new(path), None)?;
    let opened = shared.registry.get(id)?;
    let archive = crate::source::local(&opened.archive)?.clone();
    let mut entries = archive.entries()?;
    let (mut file, mut image, mut sjis) = (None, None, None);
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
            if sjis.is_none()
                && crate::preview::classify(path, data).1
                    == Some(crate::preview::TextEncoding::ShiftJis)
            {
                sjis = Some(path.to_owned());
            }
            if file.is_some() && image.is_some() && sjis.is_some() {
                break;
            }
        }
    }
    // What the root looks like in the UI's order (the first page is enough).
    let root =
        crate::listing::list_dir(&opened.archive, "", None, crate::listing::MAX_LIMIT, false)?;
    let kinds: String = root
        .entries
        .iter()
        .map(|e| {
            if e.kind == crate::listing::Kind::Dir {
                'd'
            } else {
                'f'
            }
        })
        .collect();
    let name = std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (file, head, len) =
        file.ok_or_else(|| AppError::new(ErrorKind::NotFound, "no non-empty file"))?;
    *EXPECT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Expect {
        head,
        len,
        has_image: image.is_some(),
        kinds,
        name: name.clone(),
        has_sjis: sjis.is_some(),
        work: Default::default(),
        tree_files: 0,
        url: String::new(),
        server: None,
    });
    // The tree for the tools, in the throwaway directory (removed by `cleanup`).
    let work = config_dir()
        .ok_or_else(|| AppError::new(ErrorKind::Internal, "no self-test directory"))?
        .join("work");
    let files = tree();
    for (p, data) in &files {
        let p = work.join("src").join(p);
        std::fs::create_dir_all(p.parent().unwrap_or(&work))?;
        std::fs::write(p, data)?;
    }
    // The same archive by URL. The server's threads outlive this value.
    let server = crate::rangeserver::Server::try_start(std::path::PathBuf::from(path))?;
    let url = server.url(&name);
    if let Some(x) = EXPECT.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        x.work = work.clone();
        x.tree_files = files.len() as u64;
        x.url = url.clone();
        x.server = Some(server);
    }
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    Ok(format!(
        r#"(async () => {{
  const T = window.__TAURI_INTERNALS__;
  const out = {{}};
  try {{
    for (let i = 0; i < 100 && !document.querySelector('[data-testid="file-row"]'); i++)
      await new Promise(r => setTimeout(r, 100));
    // Let the first page settle (sorted or key order), then read the rows' kinds.
    await new Promise(r => setTimeout(r, 300));
    out.rows = document.querySelectorAll('[data-testid="file-row"]').length;
    out.kinds = Array.from(document.querySelectorAll('[data-testid="file-row"]'), r => r.dataset.kind[0]).join('');
    const crumb = document.querySelector('[data-testid="crumb"]');
    out.rootCrumb = crumb ? crumb.textContent.trim() : null;
    try {{
      out.decoders = new TextDecoder('shift_jis').decode(new Uint8Array([0x93, 0xfa, 0x96, 0x7b]))
        + '|' + new TextDecoder('euc-jp').decode(new Uint8Array([0xc6, 0xfc, 0xcb, 0xdc]));
    }} catch (e) {{ out.decoders = 'error: ' + e; }}
    // Settings through IPC: save a value, read it back, put the original back.
    const before = await T.invoke('settings_load');
    await T.invoke('settings_save', {{ settings: {{ ...before, layout: {{ ...before.layout, treeWidth: 333.5 }} }} }});
    out.settingsTree = (await T.invoke('settings_load')).layout.treeWidth;
    await T.invoke('settings_save', {{ settings: before }});
    const sjis = {sjis};
    if (sjis) {{
      const info = await T.invoke('stat', {{ id: {id}, path: sjis }});
      out.sjisPreview = info.preview + '/' + info.encoding;
      const b = await (await fetch(T.convertFileSrc({id} + '/' + sjis, 'corfs'), {{ headers: {{ Range: 'bytes=0-65535' }} }})).arrayBuffer();
      const text = new TextDecoder('shift_jis').decode(b);
      out.sjisText = text.slice(0, 40);
      out.sjisClean = text.length > 0 && !text.includes('\uFFFD');
    }}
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
    // ---- Stage 2b: the tools through the real commands and task events. ----
    const ends = {{}}, events = {{}};
    const cb = T.transformCallback((m) => {{
      const e = m.payload;
      (events[e.id] ||= []).push(e);
      if (e.end) ends[e.id] = e;
    }});
    await T.invoke('plugin:event|listen', {{ event: 'task', target: {{ kind: 'Any' }}, handler: cb }});
    const until = async (f, ms = 20000) => {{
      for (let i = 0; i < ms / 20; i++) {{ const v = f(); if (v) return v; await new Promise(r => setTimeout(r, 20)); }}
      throw new Error('timed out waiting');
    }};
    const end = (id) => until(() => ends[id]);
    const pick = (role, path) => T.invoke('self_test_pick', {{ role, path }});
    const work = {work};
    try {{
      await T.invoke('start_pack', {{ source: 'forged', dest: 'forged', options: {{ dedup: 'none', caseInsensitive: false }} }});
      out.forged = 'accepted';
    }} catch (e) {{ out.forged = e.kind; }}
    const src = await pick('pack_source', work + '/src');
    const dst = await pick('pack_dest', work + '/made.corfs');
    const pid = await T.invoke('start_pack', {{ source: src.token, dest: dst.token, options: {{ dedup: 'archive', caseInsensitive: true }} }});
    const pe = await end(pid);
    out.pack = pe.end.outcome + ':' + (pe.end.result && pe.end.result.files);
    out.packEvents = events[pid].length;
    const made = await T.invoke('open_archive', {{ path: work + '/made.corfs' }});
    const vid = await T.invoke('start_verify', {{ id: made.id }});
    out.verify = (await end(vid)).end.outcome;
    const parent = await pick('extract_parent', work);
    const xid = await T.invoke('start_extract', {{ id: made.id, dir: 'A', parent: parent.token, name: 'x' }});
    const xe = await end(xid);
    out.extract = xe.end.outcome + ':' + (xe.end.result && xe.end.result.files);
    const sid = await T.invoke('start_search', {{ id: made.id, scope: '', pattern: 'NEEDLE*' }});
    const se = await end(sid);
    out.search = events[sid].flatMap(e => e.hits.map(h => h.path)).join('|') + ':' + se.end.outcome;
    const slow = await T.invoke('self_test_slow_verify', {{ id: made.id }});
    await until(() => (events[slow] || []).some(e => !e.end && e.progress.files > 0));
    out.cancelAccepted = await T.invoke('cancel_task', {{ task: slow }});
    const ce = await end(slow);
    out.slow = ce.end.outcome + ':' + ce.progress.files;
    await T.invoke('close_archive', {{ id: made.id }});
    // ---- Stage 3a: the archive by URL. ----
    const remoteUrl = {url};
    const kindOf = async (f) => {{ try {{ await f(); return 'accepted'; }} catch (e) {{ return e.kind; }} }};
    out.ftp = await kindOf(() => T.invoke('open_url', {{ url: 'ftp://127.0.0.1/a.corfs' }}));
    const rem = await T.invoke('open_url', {{ url: remoteUrl + '#fragment' }});
    out.remote = rem.info.remote;
    out.remotePath = rem.info.path;
    const rp = await T.invoke('list_dir', {{ id: rem.id, dir: '', after: null, limit: 1000, dirsOnly: false }});
    out.remoteKinds = rp.entries.map(e => e.kind[0]).join('');
    const rr = await fetch(T.convertFileSrc(rem.id + '/' + {file}, 'corfs'), {{ headers: {{ Range: 'bytes=0-15' }} }});
    out.remoteStatus = rr.status;
    out.remoteHead = Array.from(new Uint8Array(await rr.arrayBuffer()), b => b.toString(16).padStart(2, '0')).join('');
    if (img) out.remoteImg = await new Promise(res => {{
      const i = new Image();
      i.onload = () => res(i.naturalWidth + 'x' + i.naturalHeight);
      i.onerror = () => res('error');
      i.src = T.convertFileSrc(rem.id + '/' + img, 'corfs');
    }});
    const st = await T.invoke('remote_stats', {{ id: rem.id }});
    out.remoteRequests = st.requests;
    out.remoteBytes = st.bytes;
    out.remoteVerify = await kindOf(() => T.invoke('start_verify', {{ id: rem.id }}));
    out.remoteSearch = await kindOf(() => T.invoke('start_search', {{ id: rem.id, scope: '', pattern: 'x' }}));
    const signed = await T.invoke('open_url', {{ url: remoteUrl + '?X-Amz-Signature=secret' }});
    const recent = await T.invoke('recent_list');
    out.recentUrl = recent.some(r => r.path === remoteUrl);
    out.recentQuery = recent.some(r => r.path.includes('?'));
    await T.invoke('close_archive', {{ id: signed.id }});
    await T.invoke('close_archive', {{ id: rem.id }});
  }} catch (e) {{ out.error = String(e && e.message || e); }}
  await T.invoke('self_test_report', {{ report: JSON.stringify(out) }});
}})();"#,
        file = q(&file),
        image = image.as_deref().map_or("null".into(), q),
        sjis = sjis.as_deref().map_or("null".into(), q),
        work = q(&work.display().to_string()),
        url = q(&url),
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
        (
            "folders before files",
            r["kinds"]
                .as_str()
                .is_some_and(|k| !k.is_empty() && x.kinds.starts_with(k)),
        ),
        (
            "opened the archive from the command line",
            r["rootCrumb"] == x.name.as_str(),
        ),
        (
            "TextDecoder shift_jis and euc-jp",
            r["decoders"] == "日本|日本",
        ),
        ("settings round trip", r["settingsTree"] == 333.5),
        (
            "Shift_JIS text classified and decoded",
            !x.has_sjis || (r["sjisPreview"] == "text/shift_jis" && r["sjisClean"] == true),
        ),
        ("forged dialog token refused", r["forged"] == "invalid_path"),
        (
            "pack through the task layer",
            r["pack"] == format!("ok:{}", x.tree_files).as_str(),
        ),
        (
            "pack sent progress events",
            r["packEvents"].as_u64().is_some_and(|n| n >= 2),
        ),
        ("no temporary files next to the archive", {
            let names: Vec<String> = std::fs::read_dir(&x.work)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            !names.iter().any(|n| n.ends_with(".corfs-tmp"))
        }),
        ("verify of the new archive", r["verify"] == "ok"),
        // `A` in another case: the archive was made case-insensitive.
        ("extract a subtree", r["extract"] == "ok:3"),
        (
            "extracted files equal the source",
            same_tree(&x.work.join("src/a"), &x.work.join("x")),
        ),
        (
            "search finds the known name",
            r["search"] == "needle-\u{30d5}\u{30a1}\u{30a4}\u{30eb}.dat:ok",
        ),
        ("cancel accepted while running", r["cancelAccepted"] == true),
        (
            "slow verify cancelled part way",
            r["slow"].as_str().is_some_and(|s| {
                s.strip_prefix("cancelled:")
                    .and_then(|n| n.parse::<u64>().ok())
                    .is_some_and(|n| n > 0 && n < x.tree_files)
            }),
        ),
        ("non-HTTP URL refused", r["ftp"] == "invalid_url"),
        ("opened by URL as remote", r["remote"] == true),
        (
            "URL kept without its fragment",
            r["remotePath"] == x.url.as_str(),
        ),
        (
            "remote listing matches",
            r["remoteKinds"]
                .as_str()
                .is_some_and(|k| x.kinds.starts_with(k) && !k.is_empty()),
        ),
        (
            "remote range through the scheme is 206",
            r["remoteStatus"] == 206,
        ),
        ("remote bytes match", r["remoteHead"] == x.head.as_str()),
        (
            "remote image decoded",
            !x.has_image || r["remoteImg"].as_str().is_some_and(|s| s != "error"),
        ),
        (
            "remote requests counted",
            // One is enough: an archive that fits in the open's first request is read
            // from those bytes, with no further request.
            r["remoteRequests"].as_u64().is_some_and(|n| n >= 1)
                && r["remoteBytes"].as_u64().is_some_and(|n| n > 0),
        ),
        (
            "the server saw every counted request",
            x.server.as_ref().is_some_and(|s| {
                r["remoteRequests"]
                    .as_u64()
                    .is_some_and(|n| n <= s.requests())
            }),
        ),
        (
            "verify refused for remote",
            r["remoteVerify"] == "not_for_remote",
        ),
        (
            "search refused for remote",
            r["remoteSearch"] == "not_for_remote",
        ),
        ("URL in the recent list", r["recentUrl"] == true),
        (
            "no URL with a query in the recent list",
            r["recentQuery"] == false,
        ),
        ("no script error", r["error"].is_null()),
    ];
    let mut ok = true;
    for (name, pass) in checks {
        eprintln!("self-test: {} {name}", if pass { "pass" } else { "FAIL" });
        ok &= pass;
    }
    cleanup();
    if ok {
        println!("ok");
        app.exit(0);
    } else {
        app.exit(1);
    }
    Ok(())
}

fn only_in_self_test() -> AppResult<()> {
    if requested() {
        Ok(())
    } else {
        Err(AppError::new(ErrorKind::NotFound, "not in self-test mode"))
    }
}

/// Test-only stand-in for a native dialog: issues a token for `path` as if the user had
/// chosen it, so the real task commands can be driven without a person. Refused unless
/// the process runs in self-test mode (an environment variable the WebView cannot set).
#[tauri::command]
pub async fn self_test_pick(
    shared: tauri::State<'_, Shared>,
    role: crate::picks::Role,
    path: String,
) -> AppResult<crate::picks::Picked> {
    only_in_self_test()?;
    Ok(shared.picks.issue(role, std::path::PathBuf::from(path)))
}

/// Test-only: a verify that sleeps between progress reports, so that the self-test can
/// cancel a real library operation part way, however fast the machine is.
#[tauri::command]
pub async fn self_test_slow_verify(
    app: AppHandle,
    shared: tauri::State<'_, Shared>,
    id: crate::registry::ArchiveId,
) -> AppResult<crate::tasks::TaskId> {
    only_in_self_test()?;
    let a = crate::source::local(&shared.registry.get(id)?.archive)?.clone();
    shared.tasks.start(
        crate::tasks::TaskKind::Verify,
        Some(id),
        crate::commands::sink(&app),
        Box::new(move |ctx| {
            a.verify_with_progress(|p| {
                std::thread::sleep(Duration::from_millis(20));
                ctx.progress(p)
            })?;
            Ok(serde_json::json!({ "files": a.file_count() }))
        }),
    )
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
