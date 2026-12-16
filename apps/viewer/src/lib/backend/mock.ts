// In-memory fake archive for browser tests and design review (`vite --mode mock`).
// It mimics the real backend's contract: key order with folders first, cursor paging
// capped at MAX_PAGE, sorted listings of directories up to SORT_LIMIT entries, prefix
// seeks, typed errors, a case-insensitive archive (names stored folded to lower case,
// found in any case; spec/format.md 6.4), and
// settings that survive a reload (localStorage stands in for the config file).
import type {
  Api,
  AppError,
  ArchiveId,
  Picked,
  SearchHit,
  TaskEnd,
  TaskEvent,
  TaskId,
  TaskKind,
  Cursor,
  Entry,
  FileInfo,
  Located,
  OpenedArchive,
  Page,
  PreviewKind,
  RemoteStats,
  Settings,
  Sort,
  SortedPage,
  TextEncoding,
} from '../api';
import { MAX_PAGE, SEARCH_CAP, SORT_LIMIT } from '../api';
import { DEFAULT_LAYOUT } from '../layout';
import { basename, extensionOf, foldAscii, isUrl, join, parent } from '../paths';

const SAMPLE = '/Users/you/data/sample.corfs';
const BROKEN = '/Users/you/data/broken.corfs';
/** The remote archive (stage 3a): the sample's contents, opened by URL, as id 2. Other
 *  URLs fail the ways a real server can (see `openUrl`). */
const REMOTE = 'https://example.com/data/remote.corfs';
const REMOTE_ID = 2;
/** A collection manifest (several archives read as one): the sample's contents as id 3, with
 *  no header facts (the backend does not open every archive to count them). */
const COLLECTION = '/Users/you/data/world.corfs.json';
const COLLECTION_ID = 3;

interface Dir {
  path: string;
  /** Folded (as a case-insensitive archive stores them), in key order. */
  files: string[];
  dirs: string[];
  len: (name: string) => number;
}

const LOGO_PNG =
  'iVBORw0KGgoAAAANSUhEUgAAAGAAAABACAYAAADlNHIOAAABIUlEQVR42u3bwQ3CMAwFUMZhCGbizExMwiSsAQu0oilN6tivUq6O+p8CauJcrvfnq2VcGh/1BQRAfQEBUF9AANQXEAD1BQRA/Qlf4P24fVrHFACRwfaEvjasmIb6Rwa/ZVUA+POnpidCKYAR4bcilAAYGXwrRHqAM8PfggAAQL8JIoT/CyEtQKTwp/pwO2KCiOGvIQAAcOwEkcNfQuiez+hP8xkAUu+GAkiyuzkKAQAAAAAAAAAAAAAAAAAAZAMYCTYTQMrdUAAAagM4DwAAAIAzYYfyAPQF1e4L0hmnN1RvKICT+oKWRpQWlLR3vraOSMGXBBiFUOrS3Z76UcIvC9DjD9pNeTfl5wbIWl9AAAAICAAAAZ0FIFArRn0BAShb/wvVVbJpCLvNwgAAAABJRU5ErkJggg==';

const TEXTS: Record<string, string> = {
  'readme.txt':
    'CORFS サンプルアーカイブ\n========================\n\nこれはブラウザーテスト用の架空のアーカイブです。\n' +
    'tiles/ には 200,000 個のファイル（並べ替えない大きなフォルダー）、many/ には 5,000 個のフォルダー、\n' +
    'photos/ には並べ替えられる画像、text/ には Shift_JIS・EUC-JP のテキストがあります。\n\n' +
    'The quick brown fox jumps over the lazy dog.\n',
  'page.html': '<!doctype html>\n<html>\n  <body>\n    <script>alert("this must never run")</script>\n  </body>\n</html>\n',
  'vector.svg':
    '<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10" onload="alert(1)">\n  <rect width="10" height="10"/>\n</svg>\n',
  '地図.txt': '東京都の地図データ（ダミー）\n緯度 35.6812, 経度 139.7671\n',
  '大阪府.json': '{\n  "name": "大阪府",\n  "code": 27,\n  "tiles": [1, 2, 3]\n}\n',
  '読んでね.md': '# 読んでね\n\n- 日本語のファイル名\n- 日本語の本文\n',
  'leaf.txt': '一番深いところにあるファイルです。\n',
  'info.txt': 'subdirectory marker\n',
  'hello.txt': 'Written as MixedCase/Hello.TXT, stored as mixedcase/hello.txt; any case finds it.\n',
  'empty.txt': '',
  'utf8-bom.txt': '﻿BOM 付きの UTF-8 です。\n',
};

// "東京都の地図データ（ダミー）\r\n緯度 35.68, ｶﾀｶﾅ\r\n" in Shift_JIS and in EUC-JP (the same
// bytes as the Rust tests in src-tauri/src/preview.rs).
const hex = (s: string) => Uint8Array.from(s.match(/../g)!.map((h) => parseInt(h, 16)));
const SJIS = hex(
  '938c8b9e937382cc926e907d8366815b835e8169835f837e815b816a0d0a88dc937820' + '33352e36382c20b6c0b6c50d0a',
);
const EUC = hex(
  'c5ecb5fec5d4a4cec3cfbfdea5c7a1bca5bfa1caa5c0a5dfa1bca1cb0d0ab0dec5d920' + '33352e36382c208eb68ec08eb68ec50d0a',
);
/** Over 64 KiB, with the 64 KiB cut falling after a lead byte (one leading 'x'). */
function longSjis(): Uint8Array {
  const out = new Uint8Array(1 + SJIS.length * 1400);
  out[0] = 0x78;
  for (let i = 0; i < 1400; i++) out.set(SJIS, 1 + i * SJIS.length);
  return out;
}
const BYTES: Record<string, () => Uint8Array> = {
  'sjis.txt': () => SJIS,
  'euc-jp.txt': () => EUC,
  'long-sjis.txt': longSjis,
};
const ENCODING: Record<string, TextEncoding> = {
  'sjis.txt': 'shift_jis',
  'euc-jp.txt': 'shift_jis', // never EUC-JP automatically
  'long-sjis.txt': 'shift_jis',
};

const enc = new TextEncoder();
const fold = foldAscii;
/** Key order: the stored (folded) names compared as they are. */
const byKey = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

function build(): Map<string, Dir> {
  const dirs = new Map<string, Dir>();
  // Paths are written in any case below and stored folded, as the real writer does.
  const add = (path: string, files: string[], sub: string[], len?: (n: string) => number) => {
    dirs.set(fold(path), {
      path: fold(path),
      files: files.map(fold).sort(byKey),
      dirs: sub.map(fold).sort(byKey),
      len:
        len ??
        ((n) =>
          n in TEXTS
            ? enc.encode(TEXTS[n]).length
            : n in BYTES
              ? BYTES[n]().length
              : /\.png$/i.test(n) && n !== 'huge.png'
                ? logoBytes().length
                : n === 'huge.png'
                  ? 40 << 20
                  : n === 'data.bin'
                    ? 20_000
                    : 3000),
    });
  };
  add(
    '',
    ['README.txt', 'logo.png', 'page.html', 'vector.svg', 'data.bin', 'empty.txt', 'huge.png'],
    ['tiles', 'many', 'deep', '日本語', 'MixedCase', 'photos', 'text'],
  );
  const tiles = Array.from({ length: 200_000 }, (_, i) => `tile_${String(i).padStart(6, '0')}.pbf`);
  add('tiles', tiles, [], (n) => 120 + ((Number(n.slice(5, 11)) * 7919) % 9000));
  const many = Array.from({ length: 5000 }, (_, i) => `d${String(i).padStart(4, '0')}`);
  add('many', [], many);
  for (const d of many) add(`many/${d}`, ['info.txt'], []);
  let deep = 'deep';
  for (let i = 1; i <= 12; i++) {
    add(deep, [], [`L${i}`]);
    deep += `/L${i}`;
  }
  add(deep, ['leaf.txt'], []);
  add('日本語', ['大阪府.json', '読んでね.md'], ['東京都']);
  add('日本語/東京都', ['地図.txt'], []);
  add('MixedCase', ['Hello.TXT'], []);
  // Sortable: natural order (img2 before img10) differs from key order.
  const photos = Array.from({ length: 120 }, (_, i) => `img${i + 1}.png`);
  photos.push('Alpha.png', 'beta.PNG', 'notes.txt', 'Zeta.bin');
  add('photos', photos, ['album10', 'album2', 'Album1'], (n) =>
    n === 'notes.txt' ? 12 : n === 'zeta.bin' ? 99_999 : logoBytes().length + (n.length % 7) * 1000,
  );
  for (const a of ['album10', 'album2', 'Album1']) add(`photos/${a}`, ['cover.png'], []);
  add('text', ['sjis.txt', 'euc-jp.txt', 'long-sjis.txt', 'utf8-bom.txt'], []);
  return dirs;
}

let tree: Map<string, Dir> | null = null;
const dirsOf = () => (tree ??= build());

let logoCache: Uint8Array | null = null;
function logoBytes(): Uint8Array {
  return (logoCache ??= Uint8Array.from(atob(LOGO_PNG), (c) => c.charCodeAt(0)));
}

/** First `n` bytes of a file's (generated) content. */
function content(path: string, len: number, n: number): Uint8Array {
  const name = basename(path);
  if (name in TEXTS) return enc.encode(TEXTS[name]).slice(0, n);
  if (name in BYTES) return BYTES[name]().slice(0, n);
  if (/\.png$/i.test(name) && name !== 'huge.png') return logoBytes().slice(0, n);
  // Deterministic noise, seeded by the path.
  let x = 2166136261;
  for (const c of path) x = Math.imul(x ^ c.charCodeAt(0), 16777619);
  const out = new Uint8Array(Math.min(len, n));
  for (let i = 0; i < out.length; i++) {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    out[i] = x & 0xff;
  }
  return out;
}

function err(kind: AppError['kind'], message: string): AppError {
  return { kind, message };
}

function checkPath(path: string) {
  if (path === '') return;
  if (path.startsWith('/') || path.endsWith('/') || path.split('/').some((c) => c === '' || c === '.' || c === '..')) {
    throw err('invalid_path', `invalid path: ${path}`);
  }
}

function findFile(path: string): { path: string; len: number } | null {
  const d = dirsOf().get(fold(parent(path)));
  if (!d) return null;
  const name = d.files.find((f) => f === fold(basename(path)));
  return name ? { path: join(d.path, name), len: d.len(name) } : null;
}

/** Index of the first name whose key is ≥ `key` (binary search). */
function lowerBound(names: string[], key: string): number {
  let lo = 0;
  let hi = names.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (names[mid] < key) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
/** Index of the first name after `name` (folded first, as the real reader does). */
function after(names: string[], name: string): number {
  const k = fold(name);
  const i = lowerBound(names, k);
  return names[i] === k ? i + 1 : i;
}

/** The natural order of src-tauri/src/natural.rs, for the fake sorted listings. */
function natural(a: string, b: string): number {
  const x = [...a];
  const y = [...b];
  let i = 0;
  let j = 0;
  const digit = (c: string | undefined) => c !== undefined && c >= '0' && c <= '9';
  while (i < x.length && j < y.length) {
    if (digit(x[i]) && digit(y[j])) {
      let ei = i;
      let ej = j;
      while (digit(x[ei])) ei++;
      while (digit(y[ej])) ej++;
      const sx = x.slice(i, ei).join('').replace(/^0+/, '');
      const sy = y.slice(j, ej).join('').replace(/^0+/, '');
      if (sx.length !== sy.length) return sx.length - sy.length;
      if (sx !== sy) return sx < sy ? -1 : 1;
      i = ei;
      j = ej;
      continue;
    }
    const cx = fold(x[i]).codePointAt(0)!;
    const cy = fold(y[j]).codePointAt(0)!;
    if (cx !== cy) return cx - cy;
    i++;
    j++;
  }
  if (i < x.length) return 1;
  if (j < y.length) return -1;
  return a < b ? -1 : a > b ? 1 : 0;
}

function sortedEntries(d: Dir, sort: Sort): Entry[] {
  const items: Entry[] = [
    ...d.dirs.map((name) => ({ name, kind: 'dir' as const, len: null })),
    ...d.files.map((name) => ({ name, kind: 'file' as const, len: d.len(name) })),
  ];
  const ext = (e: Entry) => (e.kind === 'dir' ? '' : (extensionOf(e.name)?.toLowerCase() ?? ''));
  items.sort((a, b) => {
    if (a.kind !== b.kind) return a.kind === 'dir' ? -1 : 1;
    let o = 0;
    if (sort.key === 'kind') o = ext(a) < ext(b) ? -1 : ext(a) > ext(b) ? 1 : 0;
    if (sort.key === 'size') o = (a.len ?? 0) - (b.len ?? 0);
    if (o === 0) o = natural(a.name, b.name);
    return sort.desc ? -o : o;
  });
  return items;
}

const snapshots = new Map<string, Entry[]>();
function snapshot(d: Dir, sort: Sort): Entry[] | null {
  if (d.files.length + d.dirs.length > SORT_LIMIT) return null;
  const k = `${fold(d.path)}\0${sort.key}\0${sort.desc}`;
  let s = snapshots.get(k);
  if (!s) {
    s = sortedEntries(d, sort);
    snapshots.set(k, s);
  }
  return s;
}

function dirOf(dir: string): Dir {
  checkPath(dir);
  const d = dirsOf().get(fold(dir));
  if (!d) throw err(findFile(dir) ? 'not_a_directory' : 'not_found', dir);
  return d;
}

function listPage(d: Dir, cursor: Cursor | null, limit: number, dirsOnly: boolean): Page {
  limit = Math.min(Math.max(limit, 1), MAX_PAGE);
  const all: Entry[] = [];
  let di = 0;
  let fi = 0;
  if (cursor && cursor.dir) di = after(d.dirs, cursor.name);
  else if (cursor) {
    di = d.dirs.length;
    fi = after(d.files, cursor.name);
  }
  while (all.length < limit + 1 && di < d.dirs.length) all.push({ name: d.dirs[di++], kind: 'dir', len: null });
  while (!dirsOnly && all.length < limit + 1 && fi < d.files.length) {
    const name = d.files[fi++];
    all.push({ name, kind: 'file', len: d.len(name) });
  }
  const entries = all.slice(0, limit);
  const last = entries[entries.length - 1];
  return { entries, next: all.length > limit && last ? { name: last.name, dir: last.kind === 'dir' } : null };
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Requests "made" for the remote archive: one per read, plus the open. */
let remoteCounters: RemoteStats = { requests: 0, bytes: 0 };
const recentUrls: string[] = [];
function fetched(id: ArchiveId, bytes: number) {
  if (id !== REMOTE_ID) return;
  remoteCounters = { requests: remoteCounters.requests + 1, bytes: remoteCounters.bytes + bytes };
}
function notForRemote(id: ArchiveId) {
  if (id === REMOTE_ID) throw err('not_for_remote', 'not available for a remote archive (it would read the whole archive)');
  if (id === COLLECTION_ID) throw err('not_for_remote', 'not available for a collection (it would read every archive)');
}
const previewOf = (name: string): PreviewKind =>
  /\.(png|jpe?g|gif|webp|bmp)$/i.test(name) ? 'image' : /\.(txt|md|json|html|svg)$/i.test(name) ? 'text' : 'binary';

let changed = false;
// Kept in localStorage so that a test can change the archive and then reload the app.
const FP_KEY = 'corfs-mock-fingerprint';
const GONE_KEY = 'corfs-mock-removed';
const fingerprint = () => localStorage.getItem(FP_KEY) ?? 'mock:1';
const removed = () => localStorage.getItem(GONE_KEY) === '1';
// Lets a test act while a listing is still loading, without guessing at timings.
let listingGate: Promise<void> | null = null;
let releaseListing: (() => void) | undefined;
let dropHandler: ((paths: string[]) => void) | null = null;
let hoverHandler: ((over: boolean) => void) | null = null;
const urls = new Map<string, string>();
const SETTINGS_KEY = 'corfs-mock-settings';

declare global {
  interface Window {
    __mock?: {
      drop(paths: string[]): void;
      hover(over: boolean): void;
      change(): void;
      /** The sample file is replaced by another one (a new fingerprint). */
      replace(): void;
      /** The sample file is gone. */
      remove(): void;
      saved(): Settings | null;
      /** How the simulated tasks and dialogs behave (see `sim`). */
      tasks(o: Partial<typeof sim>): void;
      /** Holds the first page of sorted listings until called again with false. */
      holdListing(on: boolean): void;
    };
  }
}
if (typeof window !== 'undefined') {
  window.__mock = {
    drop: (p) => dropHandler?.(p),
    hover: (o) => hoverHandler?.(o),
    change: () => (changed = true),
    replace: () => localStorage.setItem(FP_KEY, 'mock:2'),
    remove: () => localStorage.setItem(GONE_KEY, '1'),
    saved: () => JSON.parse(localStorage.getItem(SETTINGS_KEY) ?? 'null'),
    tasks: (o) => Object.assign(sim, o),
    holdListing: (on) => {
      if (on) listingGate ??= new Promise<void>((r) => (releaseListing = r));
      else {
        releaseListing?.();
        listingGate = null;
      }
    },
  };
}

function opened(path = SAMPLE): OpenedArchive {
  let files = 0;
  for (const d of dirsOf().values()) files += d.files.length;
  changed = false;
  const remote = isUrl(path);
  if (path === COLLECTION) {
    return {
      id: COLLECTION_ID,
      info: {
        path,
        remote: false,
        scannable: false,
        collectionRows: 12,
        fileCount: null,
        archiveLength: null,
        blockCount: null,
        caseInsensitive: true,
        rootOffset: null,
        rootLength: null,
        indexBytes: null,
        fingerprint: '1234:5678',
        gdalPrefix: null,
      },
    };
  }
  return {
    id: remote ? REMOTE_ID : 1,
    info: {
      path,
      remote,
      scannable: !remote,
      collectionRows: null,
      fileCount: files,
      archiveLength: 1_234_567_890,
      blockCount: 3127,
      caseInsensitive: true,
      rootOffset: 64,
      rootLength: 41_234,
      indexBytes: 98_765_432,
      fingerprint: remote ? 'remote:1234567890:0badc0de' : fingerprint(),
      gdalPrefix: remote ? `/vsicorfs/${path.includes('?') ? `{/vsicurl/${path}}` : `/vsicurl/${path}`}` : `/vsicorfs/${path}`,
    },
  };
}

function locateKey(d: Dir, query: string, exact: boolean, limit: number): Located | null {
  let hit: Entry | null = null;
  const q = fold(query);
  if (exact) {
    const dn = d.dirs.find((n) => n === q);
    const fn = d.files.find((n) => n === q);
    if (dn) hit = { name: dn, kind: 'dir', len: null };
    else if (fn) hit = { name: fn, kind: 'file', len: d.len(fn) };
  } else {
    for (const [names, kind] of [
      [d.dirs, 'dir'],
      [d.files, 'file'],
    ] as const) {
      const name = names[lowerBound(names, q)];
      if (name !== undefined && name.startsWith(q)) {
        hit = { name, kind, len: kind === 'dir' ? null : d.len(name) };
        break;
      }
    }
  }
  if (!hit) return null;
  const rest = listPage(d, { name: hit.name, dir: hit.kind === 'dir' }, Math.max(1, limit - 1), false);
  return { index: null, page: { entries: [hit, ...rest.entries], next: rest.next } };
}

// ---- Simulated background tasks (stage 2b): progress over time, cancel, failures. ----

/** Knobs for tests (`window.__mock.tasks({...})`). */
const sim = {
  /** Milliseconds between progress steps. */
  tick: 100,
  steps: 20,
  packFiles: 1500,
  /** Fail at the middle step with the library's message for a symlink. */
  failPack: false,
  /** Verify finds a damaged block at the middle step. */
  corrupt: false,
  failExtract: false,
  /** What the native dialogs "return"; null = the user cancelled. */
  pickSource: '/Users/you/data/tiles-src' as string | null,
  pickParent: '/Users/you/Desktop' as string | null,
  pickDestDir: '/Users/you/data' as string | null,
};

const taskHandlers = new Set<(e: TaskEvent) => void>();
const runningTasks = new Map<TaskId, { kind: TaskKind; cancel: boolean }>();
const tokens = new Map<string, { role: string; path: string }>();
const packed = new Set<string>();
let taskSeq = 0;

function pickedOf(role: string, path: string): Picked {
  const token = `tok-${++taskSeq}-${role}`;
  tokens.set(token, { role, path });
  return { token, path, name: basename(path) };
}

function tokenPath(token: string, role: string): string {
  const t = tokens.get(token);
  if (!t || t.role !== role) throw err('invalid_path', 'unknown or expired choice; choose the location again');
  return t.path;
}

interface Sim {
  kind: TaskKind;
  archive: ArchiveId | null;
  total: number | null;
  /** Files done after `step` of `sim.steps`. */
  files: (step: number) => number;
  path: (step: number) => string;
  /** An error to fail with at the middle step. */
  fail?: AppError;
  result: () => Record<string, unknown>;
  note?: (outcome: 'ok' | 'cancelled' | 'failed') => Record<string, unknown> | null;
}

function simulate(x: Sim): TaskId {
  for (const t of runningTasks.values()) {
    if (t.kind === x.kind) throw err('busy', `a ${x.kind} task is already running`);
  }
  const id = ++taskSeq;
  const state = { kind: x.kind, cancel: false };
  runningTasks.set(id, state);
  const started = Date.now();
  let step = 0;
  const emit = (end: TaskEnd | null) => {
    const files = x.files(step);
    const ev: TaskEvent = {
      id,
      kind: x.kind,
      archive: x.archive,
      progress: { files, bytes: files * 48_213, totalFiles: x.total, path: x.path(step) },
      elapsedMs: Date.now() - started,
      hits: [],
      end,
    };
    for (const h of taskHandlers) h(ev);
  };
  const finish = (outcome: 'ok' | 'cancelled' | 'failed', error: AppError | null) => {
    clearInterval(timer);
    runningTasks.delete(id);
    emit({ outcome, result: outcome === 'ok' ? x.result() : null, error, note: x.note?.(outcome) ?? null });
  };
  // As the real backend may: the first event arrives before the start call returns.
  queueMicrotask(() => emit(null));
  const timer = setInterval(() => {
    if (state.cancel) return finish('cancelled', err('cancelled', 'cancelled'));
    step++;
    if (x.fail && step === Math.floor(sim.steps / 2)) return finish('failed', x.fail);
    if (step >= sim.steps) return finish('ok', null);
    emit(null);
  }, sim.tick);
  return id;
}

/** The search's matcher, as src-tauri/src/search.rs defines it (simple lowercase per
 *  character; substring without wildcards, whole-name glob with them). */
function nameMatcher(pattern: string): (name: string) => boolean {
  const fold = (s: string) => [...s].map((c) => ([...c.toLowerCase()].length === 1 ? c.toLowerCase() : c)).join('');
  const p = fold(pattern);
  if (!/[*?]/.test(p)) return (n) => fold(n).includes(p);
  const src = [...p].map((c) => (c === '*' ? '.*' : c === '?' ? '.' : c.replace(/[.+^${}()|[\]\\/-]/g, '\\$&'))).join('');
  const re = new RegExp(`^${src}$`, 'su');
  return (n) => re.test(fold(n));
}

function simulateSearch(scope: string, pattern: string): TaskId {
  for (const t of runningTasks.values()) if (t.kind === 'search') t.cancel = true;
  const id = ++taskSeq;
  const state = { kind: 'search' as TaskKind, cancel: false };
  runningTasks.set(id, state);
  const started = Date.now();
  const match = nameMatcher(pattern);
  const s = fold(scope);
  // Entries in the scope, lazily: folders and files of every directory below it.
  function* entries(): Generator<SearchHit> {
    for (const d of dirsOf().values()) {
      const k = fold(d.path);
      if (s !== '' && k !== s && !k.startsWith(`${s}/`)) continue;
      for (const n of d.dirs) yield { path: join(d.path, n), kind: 'dir', len: null };
      for (const n of d.files) yield { path: join(d.path, n), kind: 'file', len: d.len(n) };
    }
  }
  const it = entries();
  let scanned = 0;
  let found = 0;
  let last = '';
  const emit = (hits: SearchHit[], end: TaskEnd | null) => {
    const ev: TaskEvent = {
      id,
      kind: 'search',
      archive: 1,
      progress: { files: scanned, bytes: 0, totalFiles: null, path: last },
      elapsedMs: Date.now() - started,
      hits,
      end,
    };
    for (const h of taskHandlers) h(ev);
  };
  const done = (end: TaskEnd) => {
    clearInterval(timer);
    runningTasks.delete(id);
    emit([], end);
  };
  const timer = setInterval(() => {
    if (state.cancel) return done({ outcome: 'cancelled', result: null, error: err('cancelled', 'cancelled'), note: null });
    const hits: SearchHit[] = [];
    for (let i = 0; i < 20_000; i++) {
      const n = it.next();
      if (n.done) {
        emit(hits, null);
        return done({ outcome: 'ok', result: { hits: found, more: false, scanned }, error: null, note: null });
      }
      scanned++;
      last = n.value.path;
      if (!match(basename(n.value.path))) continue;
      if (found === SEARCH_CAP) {
        emit(hits, null);
        return done({ outcome: 'ok', result: { hits: found, more: true, scanned }, error: null, note: null });
      }
      found++;
      hits.push(n.value);
    }
    emit(hits, null);
  }, 50);
  return id;
}

export const backend: Api = {
  async startupPath() {
    return new URLSearchParams(location.search).has('open') ? SAMPLE : null;
  },
  async recentList() {
    return [
      ...recentUrls.map((path) => ({ path, exists: true })),
      { path: SAMPLE, exists: !removed() },
      { path: '/Volumes/old-disk/tiles-2019.corfs', exists: false },
    ];
  },
  async openArchive(path, expect) {
    if (isUrl(path)) {
      const o = await backend.openUrl(path);
      if (expect !== undefined && expect !== o.info.fingerprint) throw err('changed', 'the archive at the URL is not the same');
      return o;
    }
    await wait(30);
    if (path === SAMPLE && !removed()) {
      if (expect !== undefined && expect !== fingerprint()) throw err('changed', path);
      return opened();
    }
    if (path === BROKEN) throw err('corrupt', 'corrupt archive: bad magic');
    if (path === COLLECTION) return opened(path);
    // An archive "made" by a simulated pack opens (with the sample's contents).
    if (packed.has(path)) return opened(path);
    throw err('not_found', `${path}: No such file or directory`);
  },
  async pickArchive() {
    await wait(30);
    return opened();
  },
  // As src-tauri/src/remote.rs: http(s) only, no credentials, fragment dropped.
  async openUrl(input) {
    await wait(60);
    const url = input.trim().split('#')[0];
    if (!isUrl(url)) throw err('invalid_url', 'not a URL (it must start with http:// or https://)');
    if (!/^https?:\/\//i.test(url)) throw err('invalid_url', 'only http:// and https:// URLs are supported');
    const host = /^[^:]+:\/\/([^/?]*)/.exec(url)?.[1] ?? '';
    if (host.includes('@')) throw err('invalid_url', 'URLs with a user name or password are not supported');
    if (host === 'unreachable.example') throw err('http_unreachable', 'bytes 0-65535: host not found');
    if (host === 'norange.example') throw err('http_no_range', 'bytes 0-65535: server ignored the Range request (HTTP 200)');
    if (url !== REMOTE && !url.startsWith(`${REMOTE}?`)) throw err('http_not_found', 'bytes 0-65535: HTTP 404');
    remoteCounters = { requests: 1, bytes: 65_536 };
    if (!url.includes('?')) {
      recentUrls.splice(0, recentUrls.length, ...[url, ...recentUrls.filter((u) => u !== url)]);
    }
    return opened(url);
  },
  async remoteStats(id) {
    return id === REMOTE_ID ? { ...remoteCounters } : null;
  },
  async closeArchive() {},
  async checkArchive() {
    if (changed) throw err('changed', SAMPLE);
  },
  async listDir(id, dir, cursor, limit, dirsOnly): Promise<Page> {
    await wait(15);
    const d = dirOf(dir);
    const page = listPage(d, cursor, limit, dirsOnly);
    fetched(id, 40_000);
    // As the backend: a tree listing that fits in one page is shown in natural order.
    if (dirsOnly && !cursor && !page.next) page.entries.sort((a, b) => natural(a.name, b.name));
    return page;
  },
  async listSorted(id, dir, sort, offset, limit): Promise<SortedPage | null> {
    await wait(15);
    if (offset === 0 && listingGate) await listingGate;
    const d = dirOf(dir);
    const s = snapshot(d, sort);
    if (offset === 0) fetched(id, 40_000);
    if (!s) return null;
    limit = Math.min(Math.max(limit, 1), MAX_PAGE);
    return { entries: s.slice(offset, offset + limit), total: s.length, dirs: d.dirs.length };
  },
  async locate(_id, dir, sort, query, exact, limit): Promise<Located | null> {
    await wait(10);
    const d = dirOf(dir);
    if (sort) {
      const s = snapshot(d, sort);
      if (!s) throw err('internal', 'directory is not sorted');
      const q = fold(query);
      const i = s.findIndex((e) => (exact ? fold(e.name) === q : fold(e.name).startsWith(q)));
      return i < 0 ? null : { index: i, page: null };
    }
    return locateKey(d, query, exact, Math.min(Math.max(limit, 1), MAX_PAGE));
  },
  async stat(id, path): Promise<FileInfo> {
    await wait(5);
    checkPath(path);
    fetched(id, 30_000);
    const d = dirsOf().get(fold(path));
    const none = { offset: null, crc32c: null, preview: null, encoding: null };
    if (d) return { kind: 'dir', path: d.path, len: null, ...none };
    const f = findFile(path);
    if (!f) throw err('not_found', path);
    const preview = previewOf(f.path);
    let h = 0x811c9dc5;
    for (const c of f.path) h = Math.imul(h ^ c.charCodeAt(0), 16777619) >>> 0;
    return {
      kind: 'file',
      path: f.path,
      len: f.len,
      offset: 4096 + (h % 1_000_000) * 64,
      crc32c: h,
      preview,
      encoding: preview === 'text' ? (ENCODING[basename(f.path)] ?? 'utf-8') : null,
    };
  },
  async saveFile(_id, path) {
    await wait(30);
    return `/Users/you/Downloads/${basename(path)}`;
  },
  fileUrl(_id, path) {
    const f = findFile(path);
    if (!f) return 'data:,';
    let u = urls.get(f.path);
    if (!u) {
      const type = previewOf(f.path) === 'image' ? 'image/png' : 'application/octet-stream';
      u = URL.createObjectURL(new Blob([content(f.path, f.len, f.len) as BlobPart], { type }));
      urls.set(f.path, u);
    }
    return u;
  },
  async readHead(id, path, n) {
    await wait(10);
    const f = findFile(path);
    if (!f) throw err('not_found', path);
    fetched(id, Math.min(n, f.len));
    return content(f.path, f.len, n);
  },
  async onDrop(handler, hover) {
    dropHandler = handler;
    hoverHandler = hover;
    return () => {
      dropHandler = null;
      hoverHandler = null;
    };
  },
  async settingsLoad(): Promise<Settings> {
    const fallback = { layout: { ...DEFAULT_LAYOUT }, session: null };
    try {
      return JSON.parse(localStorage.getItem(SETTINGS_KEY) ?? 'null') ?? fallback;
    } catch {
      return fallback;
    }
  },
  async settingsSave(s) {
    localStorage.setItem(SETTINGS_KEY, JSON.stringify(s));
  },
  async pickFolder(role) {
    await wait(20);
    const p = role === 'pack_source' ? sim.pickSource : sim.pickParent;
    return p === null ? null : pickedOf(role, p);
  },
  async pickPackDest(name) {
    await wait(20);
    return sim.pickDestDir === null ? null : pickedOf('pack_dest', `${sim.pickDestDir}/${name}`);
  },
  async claimDroppedFolder(path) {
    // A path without an extension stands for a folder.
    return /\.[^/]+$/.test(basename(path)) ? null : pickedOf('pack_source', path);
  },
  async startPack(source, dest, options) {
    const src = tokenPath(source, 'pack_source');
    const dst = tokenPath(dest, 'pack_dest');
    if (dst === SAMPLE || basename(dst).startsWith('exists')) throw err('exists', `${dst}: already exists`);
    const n = sim.packFiles;
    return simulate({
      kind: 'pack',
      archive: null,
      // As the real one: packing does not count the tree ahead.
      total: null,
      files: (step) => Math.round((n * step) / sim.steps),
      path: (step) => `tiles/14/${14_550 + step}/${6_451 + ((step * 37) % 300)}.png`,
      fail: sim.failPack
        ? err('invalid_path', `${src}/tiles/14/link.png: not a regular file or directory (symlinks and special files are not supported)`)
        : undefined,
      result: () => {
        packed.add(dst);
        const deduped = options.dedup === 'none' ? 0 : 37;
        return {
          path: dst,
          files: n,
          dirs: 42,
          dataBytes: (n - deduped) * 48_213,
          dedupedFiles: deduped,
          dedupedBytes: deduped * 48_213,
          indexBytes: 61_440,
          archiveBytes: (n - deduped) * 48_213 + 61_504,
        };
      },
    });
  },
  async startVerify(id) {
    await wait(5);
    notForRemote(id);
    const total = opened().info.fileCount ?? 0;
    return simulate({
      kind: 'verify',
      archive: id,
      total,
      files: (step) => Math.round((total * step) / sim.steps),
      path: (step) => `tiles/tile_${String(step * 9_999).padStart(6, '0')}.pbf`,
      fail: sim.corrupt ? err('corrupt', 'index block 1534: checksum mismatch') : undefined,
      result: () => ({ files: total }),
    });
  },
  async startExtract(id, dir, parentToken, name) {
    await wait(5);
    notForRemote(id);
    const d = dirOf(dir);
    const parentPath = tokenPath(parentToken, 'extract_parent');
    if (name.includes('/') || name === '.' || name === '..') throw err('invalid_path', `"${name}": not a valid folder name`);
    const out = name === '' ? parentPath : `${parentPath}/${name}`;
    const total = dir === '' ? (opened().info.fileCount ?? 0) : null;
    const n = dir === '' ? (opened().info.fileCount ?? 0) : d.files.length + d.dirs.length * 3;
    // The app's rule: only a folder made by this extract (a new name) is removed.
    const cleanup = name === '' ? 'kept_preexisting' : 'removed';
    return simulate({
      kind: 'extract',
      archive: id,
      total,
      files: (step) => Math.round((n * step) / sim.steps),
      path: (step) => join(dir, `part-${step}/file-${step * 7}.bin`),
      fail: sim.failExtract ? err('io', `${out}/part-9/file-63.bin: No space left on device (os error 28)`) : undefined,
      result: () => ({ files: n, out }),
      note: (outcome) => (outcome === 'ok' ? { out } : { out, cleanup }),
    });
  },
  async startSearch(id, scope, pattern) {
    await wait(5);
    notForRemote(id);
    dirOf(scope);
    return simulateSearch(scope, pattern);
  },
  async cancelTask(task) {
    const t = runningTasks.get(task);
    if (!t) return false;
    t.cancel = true;
    return true;
  },
  async onTask(handler) {
    taskHandlers.add(handler);
    return () => taskHandlers.delete(handler);
  },
};
