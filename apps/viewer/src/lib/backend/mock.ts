// In-memory fake archive for browser tests and design review (`vite --mode mock`).
// It mimics the real backend's contract: key order (files, then subdirectories),
// cursor paging capped at MAX_PAGE, typed errors, case-insensitive lookups.
import type { Api, AppError, Cursor, Entry, FileInfo, OpenedArchive, Page, PreviewKind } from '../api';
import { MAX_PAGE } from '../api';
import { basename, foldAscii, join, parent } from '../paths';

const SAMPLE = '/Users/you/data/sample.corfs';
const BROKEN = '/Users/you/data/broken.corfs';

interface Dir {
  path: string;
  /** Sorted by folded name, like a case-insensitive archive. */
  files: string[];
  dirs: string[];
  len: (name: string) => number;
}

const LOGO_PNG =
  'iVBORw0KGgoAAAANSUhEUgAAAGAAAABACAYAAADlNHIOAAABIUlEQVR42u3bwQ3CMAwFUMZhCGbizExMwiSsAQu0oilN6tivUq6O+p8CauJcrvfnq2VcGh/1BQRAfQEBUF9AANQXEAD1BQRA/Qlf4P24fVrHFACRwfaEvjasmIb6Rwa/ZVUA+POnpidCKYAR4bcilAAYGXwrRHqAM8PfggAAQL8JIoT/CyEtQKTwp/pwO2KCiOGvIQAAcOwEkcNfQuiez+hP8xkAUu+GAkiyuzkKAQAAAAAAAAAAAAAAAAAAZAMYCTYTQMrdUAAAagM4DwAAAIAzYYfyAPQF1e4L0hmnN1RvKICT+oKWRpQWlLR3vraOSMGXBBiFUOrS3Z76UcIvC9DjD9pNeTfl5wbIWl9AAAAICAAAAZ0FIFArRn0BAShb/wvVVbJpCLvNwgAAAABJRU5ErkJggg==';

const TEXTS: Record<string, string> = {
  'README.txt':
    'CORFS サンプルアーカイブ\n========================\n\nこれはブラウザーテスト用の架空のアーカイブです。\n' +
    'tiles/ には 200,000 個のファイル、many/ には 5,000 個のフォルダーがあります。\n\n' +
    'The quick brown fox jumps over the lazy dog.\n',
  'page.html': '<!doctype html>\n<html>\n  <body>\n    <script>alert("this must never run")</script>\n  </body>\n</html>\n',
  'vector.svg':
    '<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10" onload="alert(1)">\n  <rect width="10" height="10"/>\n</svg>\n',
  '地図.txt': '東京都の地図データ（ダミー）\n緯度 35.6812, 経度 139.7671\n',
  '大阪府.json': '{\n  "name": "大阪府",\n  "code": 27,\n  "tiles": [1, 2, 3]\n}\n',
  '読んでね.md': '# 読んでね\n\n- 日本語のファイル名\n- 日本語の本文\n',
  'leaf.txt': '一番深いところにあるファイルです。\n',
  'info.txt': 'subdirectory marker\n',
  'ReadMe.TXT': 'Stored as ReadMe.TXT; any case finds it in this archive.\n',
  'empty.txt': '',
};

const enc = new TextEncoder();
const fold = foldAscii;
const byFold = (a: string, b: string) => (fold(a) < fold(b) ? -1 : fold(a) > fold(b) ? 1 : 0);

function build(): Map<string, Dir> {
  const dirs = new Map<string, Dir>();
  const add = (path: string, files: string[], sub: string[], len?: (n: string) => number) => {
    dirs.set(fold(path), {
      path,
      files: [...files].sort(byFold),
      dirs: [...sub].sort(byFold),
      len: len ?? ((n) => (n in TEXTS ? enc.encode(TEXTS[n]).length : n === 'logo.png' ? logoBytes().length : n === 'huge.png' ? 40 << 20 : n === 'data.bin' ? 20_000 : 3000)),
    });
  };
  add('', ['README.txt', 'logo.png', 'page.html', 'vector.svg', 'data.bin', 'empty.txt', 'huge.png'], [
    'tiles',
    'many',
    'deep',
    '日本語',
    'MixedCase',
  ]);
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
  add('MixedCase', ['ReadMe.TXT'], []);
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
  if (name === 'logo.png') return logoBytes().slice(0, n);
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
  const name = d.files.find((f) => fold(f) === fold(basename(path)));
  return name ? { path: join(d.path, name), len: d.len(name) } : null;
}

/** Index of the first name sorting after `name` (binary search). */
function after(names: string[], name: string): number {
  let lo = 0;
  let hi = names.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (byFold(names[mid], name) <= 0) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
const previewOf = (name: string): PreviewKind =>
  /\.(png|jpe?g|gif|webp|bmp)$/i.test(name) ? 'image' : /\.(txt|md|json|html|svg)$/i.test(name) ? 'text' : 'binary';

let changed = false;
let dropHandler: ((paths: string[]) => void) | null = null;
let hoverHandler: ((over: boolean) => void) | null = null;
const urls = new Map<string, string>();

declare global {
  interface Window {
    __mock?: { drop(paths: string[]): void; hover(over: boolean): void; change(): void };
  }
}
if (typeof window !== 'undefined') {
  window.__mock = {
    drop: (p) => dropHandler?.(p),
    hover: (o) => hoverHandler?.(o),
    change: () => (changed = true),
  };
}

function opened(): OpenedArchive {
  let files = 0;
  for (const d of dirsOf().values()) files += d.files.length;
  changed = false;
  return {
    id: 1,
    info: {
      path: SAMPLE,
      fileCount: files,
      archiveLength: 1_234_567_890,
      blockCount: 3127,
      caseInsensitive: true,
      rootOffset: 64,
      rootLength: 41_234,
    },
  };
}

export const backend: Api = {
  async startupPath() {
    return new URLSearchParams(location.search).has('open') ? SAMPLE : null;
  },
  async recentList() {
    return [
      { path: SAMPLE, exists: true },
      { path: '/Volumes/old-disk/tiles-2019.corfs', exists: false },
    ];
  },
  async openArchive(path) {
    await wait(30);
    if (path === SAMPLE) return opened();
    if (path === BROKEN) throw err('corrupt', 'corrupt archive: bad magic');
    throw err('not_found', `${path}: No such file or directory`);
  },
  async pickArchive() {
    await wait(30);
    return opened();
  },
  async closeArchive() {},
  async checkArchive() {
    if (changed) throw err('changed', SAMPLE);
  },
  async listDir(_id, dir, cursor: Cursor | null, limit, dirsOnly): Promise<Page> {
    await wait(15);
    checkPath(dir);
    const d = dirsOf().get(fold(dir));
    if (!d) throw err(findFile(dir) ? 'not_a_directory' : 'not_found', dir);
    limit = Math.min(Math.max(limit, 1), MAX_PAGE);
    const all: Entry[] = [];
    let fi = dirsOnly ? d.files.length : 0;
    let di = 0;
    if (cursor && cursor.dir) {
      fi = d.files.length;
      di = after(d.dirs, cursor.name);
    } else if (cursor) {
      fi = after(d.files, cursor.name);
    }
    while (all.length < limit + 1 && fi < d.files.length) {
      const name = d.files[fi++];
      all.push({ name, kind: 'file', len: d.len(name) });
    }
    while (all.length < limit + 1 && di < d.dirs.length) all.push({ name: d.dirs[di++], kind: 'dir', len: null });
    const entries = all.slice(0, limit);
    const last = entries[entries.length - 1];
    return { entries, next: all.length > limit && last ? { name: last.name, dir: last.kind === 'dir' } : null };
  },
  async stat(_id, path): Promise<FileInfo> {
    await wait(5);
    checkPath(path);
    if (dirsOf().has(fold(path))) return { kind: 'dir', len: null, preview: null };
    const f = findFile(path);
    if (!f) throw err('not_found', path);
    return { kind: 'file', len: f.len, preview: previewOf(f.path) };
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
  async readHead(_id, path, n) {
    await wait(10);
    const f = findFile(path);
    if (!f) throw err('not_found', path);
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
};
