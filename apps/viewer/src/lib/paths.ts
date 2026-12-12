// Archive paths are '/'-separated with no leading or trailing '/'; '' is the root
// (spec/format.md §6.1). Validation is the backend's job: these helpers only shape.

/** What the user typed into the path bar, as an archive path: surrounding spaces and
 *  leading/trailing slashes dropped (people paste `/a/b/` from elsewhere). Inner
 *  oddities (`a//b`, `..`) are left for the backend to reject. */
export function normalizeInput(s: string): string {
  return s.trim().replace(/^\/+/, '').replace(/\/+$/, '');
}

export function join(dir: string, name: string): string {
  return dir === '' ? name : `${dir}/${name}`;
}

export function parent(path: string): string {
  const i = path.lastIndexOf('/');
  return i < 0 ? '' : path.slice(0, i);
}

export function basename(path: string): string {
  return path.slice(path.lastIndexOf('/') + 1);
}

/** The root, then each ancestor down to `path` itself: 'a/b' -> ['', 'a', 'a/b']. */
export function ancestors(path: string): string[] {
  if (path === '') return [''];
  const parts = path.split('/');
  return ['', ...parts.map((_, i) => parts.slice(0, i + 1).join('/'))];
}

/** ASCII-only case folding, exactly as the format defines it (spec §6.4). */
export function foldAscii(s: string): string {
  return s.replace(/[A-Z]/g, (c) => c.toLowerCase());
}

export function sameName(a: string, b: string, caseInsensitive: boolean): boolean {
  return caseInsensitive ? foldAscii(a) === foldAscii(b) : a === b;
}
