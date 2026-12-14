import { describe, expect, it } from 'vitest';
import type { Cursor, Entry, Located, Page, Sort, SortedPage } from './api';
import { DirListing, type ListingBackend } from './listing';
import { OffsetList, PagedList } from './paging';

/** A fake directory: `dirs` folders then `files` files, all in key order already. */
function fake(dirs: number, files: number, sortLimit: number) {
  const entries: Entry[] = [
    ...Array.from({ length: dirs }, (_, i) => ({ name: `d${String(i).padStart(6, '0')}`, kind: 'dir' as const, len: null })),
    ...Array.from({ length: files }, (_, i) => ({ name: `f${String(i).padStart(6, '0')}`, kind: 'file' as const, len: i })),
  ];
  const calls = { sorted: 0, dir: 0, locate: 0 };
  const pos = (c: Cursor) => entries.findIndex((e) => e.name === c.name && (e.kind === 'dir') === c.dir);
  const pageFrom = (start: number, limit: number): Page => {
    const slice = entries.slice(start, start + limit);
    const last = slice[slice.length - 1];
    const more = start + limit < entries.length;
    return { entries: slice, next: more && last ? { name: last.name, dir: last.kind === 'dir' } : null };
  };
  const backend: ListingBackend = {
    async listSorted(sort: Sort, offset: number, limit: number): Promise<SortedPage | null> {
      calls.sorted++;
      if (entries.length > sortLimit) return null;
      // "Sorted" here is reversed within each group when desc, to tell orders apart.
      const ordered = sort.desc
        ? [...entries.slice(0, dirs).reverse(), ...entries.slice(dirs).reverse()]
        : entries;
      return { entries: ordered.slice(offset, offset + limit), total: entries.length, dirs };
    },
    async listDir(after: Cursor | null, limit: number): Promise<Page> {
      calls.dir++;
      return pageFrom(after ? pos(after) + 1 : 0, limit);
    },
    async locate(sort: Sort | null, query: string, exact: boolean, limit: number): Promise<Located | null> {
      calls.locate++;
      const i = entries.findIndex((e) => (exact ? e.name === query : e.name.startsWith(query)));
      if (i < 0) return null;
      if (sort) return { index: i, page: null };
      return { index: null, page: pageFrom(i, limit) };
    },
  };
  return { entries, calls, backend };
}

const opts = (onChange = () => {}) => ({ pageSize: 100, keepPages: 4, onChange });
const NAME: Sort = { key: 'name', desc: false };

describe('DirListing', () => {
  it('a small directory is sorted and read by offset, with an exact count at once', async () => {
    const f = fake(30, 470, 1000);
    const l = new DirListing(f.backend, NAME, opts());
    expect(l.mode).toBe('probing');
    expect(l.displayCount).toBe(1);
    await l.start();
    expect(l.mode).toBe('sorted');
    expect(l.count).toBe(500);
    expect(l.done).toBe(true);
    expect(l.dirs).toBe(30);
    expect(l.get(0)?.name).toBe('d000000');
    expect(l.get(150)).toBeUndefined();
    // Random access: the last page directly, no walk through the middle.
    const before = f.calls.sorted;
    await l.ensure(480, 499);
    expect(f.calls.sorted).toBe(before + 1);
    expect(l.get(499)?.name).toBe('f000469');
    // Type-ahead gives the index straight from the backend.
    expect(await l.find('f00012', false)).toBe(30 + 120);
    expect(await l.find('zzz', false)).toBeNull();
    expect(l.anchored).toBe(false);
  });

  it('a big directory is read in key order with an honest count', async () => {
    const f = fake(5, 2000, 1000);
    const l = new DirListing(f.backend, NAME, opts());
    await l.start();
    expect(l.mode).toBe('key');
    expect(l.count).toBe(100);
    expect(l.done).toBe(false);
    expect(l.displayCount).toBe(101);
    expect(l.dirs).toBeNull();
    expect(l.get(4)?.kind).toBe('dir');
    expect(l.get(5)?.name).toBe('f000000');
  });

  it('type-ahead in key order selects a loaded row, or re-anchors the list at the hit', async () => {
    const f = fake(5, 100_000, 1000);
    let changes = 0;
    const l = new DirListing(f.backend, NAME, opts(() => changes++));
    await l.start();
    // Among the loaded rows: its real index, no re-anchoring.
    expect(await l.find('f000050', false)).toBe(55);
    expect(l.anchored).toBe(false);
    // Far beyond them: the list restarts at the hit.
    const dirCalls = f.calls.dir;
    expect(await l.find('f09', false)).toBe(0);
    expect(l.anchored).toBe(true);
    expect(f.calls.dir, 'nothing before the hit is read').toBe(dirCalls);
    expect(l.get(0)?.name).toBe('f090000');
    expect(l.count).toBe(100);
    // Paging on from the anchor, and back again after eviction.
    for (let i = 0; i < 1000; i += 100) await l.ensure(i, i + 10);
    expect(l.get(999)?.name).toBe('f090999');
    await l.ensure(0, 5);
    expect(l.get(0)?.name).toBe('f090000');
    // Back to the start.
    l.unanchor();
    expect(l.anchored).toBe(false);
    await l.ensure(0, 0);
    expect(l.get(0)?.name).toBe('d000000');
    expect(changes).toBeGreaterThan(0);
  });

  it('a probe error is retried', async () => {
    const f = fake(1, 1, 10);
    let fail = true;
    const backend = {
      ...f.backend,
      listSorted: (s: Sort, o: number, n: number) => (fail ? Promise.reject({ kind: 'io', message: 'x' }) : f.backend.listSorted(s, o, n)),
    };
    const l = new DirListing(backend, NAME, opts());
    await l.start();
    expect(l.error?.kind).toBe('io');
    expect(l.displayCount).toBe(0);
    fail = false;
    l.retry();
    await new Promise((r) => setTimeout(r, 0));
    expect(l.error).toBeNull();
    expect(l.count).toBe(2);
  });
});

describe('OffsetList', () => {
  it('keeps a bounded window of pages', async () => {
    const f = fake(0, 100_000, 100_000);
    const first = (await f.backend.listSorted(NAME, 0, 100))!;
    const l = new OffsetList((o, n) => f.backend.listSorted(NAME, o, n), first, { pageSize: 100, keepPages: 4 });
    for (let i = 0; i < 100_000; i += 2_500) {
      await l.ensure(i, i + 30);
      expect(l.loadedPages).toBeLessThanOrEqual(4);
    }
    expect(l.get(97_500)?.name).toBe('f097500');
    expect(l.get(0)).toBeUndefined();
    // Out-of-range requests are clamped to the last page.
    await l.ensure(200_000, 200_010);
    expect(l.get(99_999)?.name).toBe('f099999');
  });

  it('an empty directory loads nothing more', async () => {
    const l = new OffsetList(async () => null, { entries: [], total: 0, dirs: 0 });
    await l.ensure(0, 10);
    expect(l.count).toBe(0);
    expect(l.error).toBeNull();
  });
});

describe('PagedList anchored', () => {
  it('starts from a given page and refetches page 0 with a null cursor', async () => {
    const seen: (Cursor | null)[] = [];
    const fetch = async (after: Cursor | null, limit: number): Promise<Page> => {
      seen.push(after);
      const start = after ? Number(after.name) + 1 : 500;
      const entries = Array.from({ length: limit }, (_, i) => ({ name: String(start + i), kind: 'file' as const, len: 0 }));
      return { entries, next: { name: entries[limit - 1].name, dir: false } };
    };
    const initial = await fetch(null, 10);
    seen.length = 0;
    const l = new PagedList(fetch, { pageSize: 10, keepPages: 2, initial, anchored: true });
    expect(l.anchored).toBe(true);
    expect(l.get(0)?.name).toBe('500');
    expect(l.indexOf({ name: '505', kind: 'file', len: 0 })).toBe(5);
    for (let i = 10; i <= 40; i += 10) await l.ensure(i, i + 5);
    expect(l.get(40)?.name).toBe('540');
    await l.ensure(0, 0);
    expect(seen.at(-1)).toBeNull();
    expect(l.get(0)?.name).toBe('500');
  });
});
