// Which breadcrumb segments fit: the root and the last segment always stay, then as
// many as fit counting back from the end; the rest collapse into one "…" menu in the
// middle (the nearest folders matter most, the root anchors the path).

export interface Collapsed {
  /** Indices shown, in order. */
  shown: number[];
  /** Indices behind the "…" menu (between shown[0] and the rest), in order. */
  hidden: number[];
}

/**
 * `widths[i]` is segment i's width including its separator; `avail` the room; `more`
 * the width of the "…" button with its separator.
 */
export function collapse(widths: number[], avail: number, more: number): Collapsed {
  const n = widths.length;
  const all = widths.reduce((a, b) => a + b, 0);
  if (n <= 2 || all <= avail) return { shown: widths.map((_, i) => i), hidden: [] };
  let used = widths[0] + widths[n - 1] + more;
  let first = n - 1; // first index of the kept tail
  while (first - 1 > 0 && used + widths[first - 1] <= avail) {
    first--;
    used += widths[first];
  }
  const shown = [0];
  const hidden: number[] = [];
  for (let i = 1; i < n; i++) (i < first ? hidden : shown).push(i);
  return { shown, hidden };
}

/** Segments of a directory path: '' (the root), then each ancestor down to `dir`. */
export function segments(dir: string): { name: string; path: string }[] {
  const out = [{ name: '', path: '' }];
  if (dir === '') return out;
  const parts = dir.split('/');
  parts.forEach((name, i) => out.push({ name, path: parts.slice(0, i + 1).join('/') }));
  return out;
}
