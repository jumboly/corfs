import { describe, expect, it } from 'vitest';
import type { Cursor, Entry, Page } from './api';
import { MAX_SCROLL_HEIGHT, PagedList, layout, revealScrollTop, scrollTopFor } from './paging';

/** A fake directory of `n` files served like the backend: key order, cursor = last name. */
function source(n: number, failAt = -1) {
  const names = Array.from({ length: n }, (_, i) => `f${String(i).padStart(7, '0')}`);
  const calls: (Cursor | null)[] = [];
  const fetch = async (after: Cursor | null, limit: number): Promise<Page> => {
    calls.push(after);
    const start = after ? names.indexOf(after.name) + 1 : 0;
    if (start === failAt) throw { kind: 'io', message: 'boom' };
    const entries: Entry[] = names.slice(start, start + limit).map((name) => ({ name, kind: 'file', len: 1 }));
    const more = start + limit < names.length;
    return { entries, next: more ? { name: entries[entries.length - 1].name, dir: false } : null };
  };
  return { names, calls, fetch };
}

describe('PagedList', () => {
  it('pages forward, counts honestly, and stops at the end', async () => {
    const s = source(1050);
    const l = new PagedList(s.fetch, { pageSize: 100 });
    expect(l.count).toBe(0);
    expect(l.displayCount).toBe(1);
    await l.ensure(0, 10);
    expect(l.count).toBe(100);
    expect(l.done).toBe(false);
    expect(l.displayCount).toBe(101);
    expect(l.get(0)?.name).toBe('f0000000');
    expect(l.get(99)?.name).toBe('f0000099');
    expect(l.get(100)).toBeUndefined();
    // Asking for the loading row fetches the next page.
    await l.ensure(100, 100);
    expect(l.count).toBe(200);
    while (!l.done) await l.ensure(l.count, l.count);
    expect(l.count).toBe(1050);
    expect(l.displayCount).toBe(1050);
    expect(l.get(1049)?.name).toBe('f0001049');
  });

  it('keeps a bounded window and re-reads evicted pages from their cursors', async () => {
    const s = source(5000);
    const l = new PagedList(s.fetch, { pageSize: 100, keepPages: 4 });
    for (let i = 0; i < 5000; i += 100) await l.ensure(i, i + 30);
    expect(l.done).toBe(true);
    expect(l.loadedPages).toBeLessThanOrEqual(4);
    expect(l.get(0)).toBeUndefined();
    const before = s.calls.length;
    await l.ensure(250, 260);
    expect(s.calls.length).toBe(before + 1);
    expect(s.calls[s.calls.length - 1]).toEqual({ name: 'f0000199', dir: false });
    expect(l.get(250)?.name).toBe('f0000250');
    expect(l.loadedPages).toBeLessThanOrEqual(4);
  });

  it('does not fetch the same page twice concurrently', async () => {
    const s = source(300);
    const l = new PagedList(s.fetch, { pageSize: 100 });
    await Promise.all([l.ensure(0, 5), l.ensure(0, 5), l.ensure(10, 20)]);
    expect(s.calls.length).toBe(1);
  });

  it('loadToEnd walks every page once', async () => {
    const s = source(2345);
    const l = new PagedList(s.fetch, { pageSize: 1000, keepPages: 2 });
    await l.loadToEnd();
    expect(l.count).toBe(2345);
    expect(s.calls.length).toBe(3);
    expect(l.get(2344)?.name).toBe('f0002344');
  });

  it('an empty directory is done after one page', async () => {
    const l = new PagedList(source(0).fetch, { pageSize: 100 });
    await l.ensure(0, 0);
    expect(l.done).toBe(true);
    expect(l.displayCount).toBe(0);
  });

  it('reports errors and can retry', async () => {
    const s = source(300, 100);
    let changes = 0;
    const l = new PagedList(s.fetch, { pageSize: 100, onChange: () => changes++ });
    await l.ensure(0, 0);
    await l.ensure(100, 100);
    expect(l.error?.kind).toBe('io');
    expect(l.displayCount).toBe(100);
    l.retry();
    expect(l.error).toBeNull();
    expect(changes).toBeGreaterThan(1);
  });

  it('ignores responses after dispose', async () => {
    const s = source(300);
    const l = new PagedList(s.fetch, { pageSize: 100 });
    const p = l.ensure(0, 0);
    l.dispose();
    await p;
    expect(l.count).toBe(0);
  });
});

describe('virtual layout', () => {
  const rowH = 28;
  const view = 560; // 20 rows

  it('maps scrollTop to rows one to one for ordinary lists', () => {
    expect(layout(1000, rowH, view, 0)).toEqual({ height: 28000, first: 0, offset: 0 });
    expect(layout(1000, rowH, view, 28 * 10 + 5)).toEqual({ height: 28000, first: 10, offset: 280 });
    expect(scrollTopFor(10, 1000, rowH, view)).toBe(280);
  });

  it('scales very long lists into a bounded height and reaches both ends', () => {
    const rows = 5_000_000;
    const top = layout(rows, rowH, view, 0);
    expect(top.height).toBe(MAX_SCROLL_HEIGHT);
    expect(top.first).toBe(0);
    const maxScroll = MAX_SCROLL_HEIGHT - view;
    const end = layout(rows, rowH, view, maxScroll);
    // The last full screen: rows - 20 at the top.
    expect(end.first).toBe(rows - 20);
    expect(end.offset).toBeCloseTo(maxScroll, 5);
    // scrollTopFor is the inverse.
    const st = scrollTopFor(1_234_567, rows, rowH, view);
    expect(layout(rows, rowH, view, st).first).toBe(1_234_567);
  });

  it('reveals a row above or below the viewport', () => {
    expect(revealScrollTop(5, 1000, rowH, view, 0)).toBeNull();
    expect(revealScrollTop(19, 1000, rowH, view, 0)).toBeNull();
    expect(revealScrollTop(20, 1000, rowH, view, 0)).toBe(28);
    expect(revealScrollTop(3, 1000, rowH, view, 280)).toBe(84);
    const rows = 5_000_000;
    const st = revealScrollTop(4_000_000, rows, rowH, view, 0)!;
    const l = layout(rows, rowH, view, st);
    const y = l.offset + (4_000_000 - l.first) * rowH - st;
    expect(y).toBeGreaterThanOrEqual(-0.01);
    expect(y + rowH).toBeLessThanOrEqual(view + 0.01);
  });
});
