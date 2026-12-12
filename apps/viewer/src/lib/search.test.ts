import { describe, expect, it } from 'vitest';
import type { SearchHit, TaskEnd, TaskEvent } from './api';
import { DEBOUNCE_MS, SearchSession, type SearchBackend, type Timers } from './search';

/** Timers driven by hand. */
function fakeTimers() {
  let now = 0;
  let next = 1;
  const pending = new Map<number, { at: number; fn: () => void }>();
  const timers: Timers = {
    set(fn, ms) {
      const id = next++;
      pending.set(id, { at: now + ms, fn });
      return id;
    },
    clear(h) {
      pending.delete(h as number);
    },
  };
  return {
    timers,
    advance(ms: number) {
      now += ms;
      for (const [id, t] of [...pending]) {
        if (t.at <= now) {
          pending.delete(id);
          t.fn();
        }
      }
    },
    get pending() {
      return pending.size;
    },
  };
}

/** A backend whose start resolves when told to; records starts and cancels. */
function fakeBackend() {
  let id = 0;
  const starts: { scope: string; pattern: string; id: number; resolve: () => void }[] = [];
  const cancels: number[] = [];
  const backend: SearchBackend = {
    start(scope, pattern) {
      const task = ++id;
      return new Promise((res) => starts.push({ scope, pattern, id: task, resolve: () => res(task) }));
    },
    async cancel(task) {
      cancels.push(task);
      return true;
    },
  };
  return { backend, starts, cancels };
}

const hit = (p: string): SearchHit => ({ path: p, kind: 'file', len: 1 });
function ev(id: number, hits: SearchHit[], end: TaskEnd | null = null, scanned = 0): TaskEvent {
  return { id, kind: 'search', archive: 1, progress: { files: scanned, bytes: 0, totalFiles: null, path: '' }, elapsedMs: 0, hits, end };
}
const ok = (more = false): TaskEnd => ({ outcome: 'ok', result: { hits: 0, more, scanned: 0 }, error: null, note: null });
const flush = () => new Promise((r) => setTimeout(r, 0));

describe('SearchSession', () => {
  it('debounces typing into one search', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers);
    s.type('t');
    t.advance(100);
    s.type('ti');
    t.advance(100);
    s.type('til');
    expect(b.starts).toHaveLength(0);
    t.advance(DEBOUNCE_MS);
    expect(b.starts.map((x) => x.pattern)).toEqual(['til']);
    expect(s.running).toBe(true);
  });

  it('streams hits, ends, and keeps events of the current search only', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers);
    s.scope = 'tiles';
    s.type('a');
    t.advance(DEBOUNCE_MS);
    // The backend reports before the start command returns: kept, applied later.
    s.onEvent(ev(1, [hit('tiles/a1')]));
    b.starts[0].resolve();
    await flush();
    expect(s.hits.map((h) => h.path)).toEqual(['tiles/a1']);
    s.onEvent(ev(1, [hit('tiles/a2')], null, 50));
    s.onEvent(ev(99, [hit('elsewhere')]));
    s.onEvent({ ...ev(1, []), kind: 'verify' });
    expect(s.hits).toHaveLength(2);
    expect(s.scanned).toBe(50);
    s.onEvent(ev(1, [hit('tiles/a3')], ok()));
    expect(s.running).toBe(false);
    expect(s.hits).toHaveLength(3);
    expect(s.more).toBe(false);
    // Nothing after the end.
    s.onEvent(ev(1, [hit('late')]));
    expect(s.hits).toHaveLength(3);
  });

  it('a new pattern cancels the running search and ignores its late events', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers);
    s.type('a');
    t.advance(DEBOUNCE_MS);
    b.starts[0].resolve();
    await flush();
    s.onEvent(ev(1, [hit('a')]));
    s.type('ab');
    t.advance(DEBOUNCE_MS);
    expect(b.cancels).toEqual([1]);
    expect(s.hits).toEqual([]);
    s.onEvent(ev(1, [hit('old')], { outcome: 'cancelled', result: null, error: { kind: 'cancelled', message: '' }, note: null }));
    b.starts[1].resolve();
    await flush();
    s.onEvent(ev(2, [hit('ab')], ok()));
    expect(s.hits.map((h) => h.path)).toEqual(['ab']);
    expect(s.stopped).toBe(false);
  });

  it('a start that resolves after a newer one began is cancelled at once', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers);
    s.type('a');
    t.advance(DEBOUNCE_MS);
    s.setScope('x'); // restarts at once, while the first start is in flight
    b.starts[1].resolve();
    await flush();
    b.starts[0].resolve();
    await flush();
    expect(b.cancels).toContain(1);
    s.onEvent(ev(1, [hit('stale')]));
    s.onEvent(ev(2, [hit('x/fresh')]));
    expect(s.hits.map((h) => h.path)).toEqual(['x/fresh']);
    expect(b.starts[1].scope).toBe('x');
  });

  it('stop keeps the results; close clears everything', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers);
    s.type('a');
    t.advance(DEBOUNCE_MS);
    b.starts[0].resolve();
    await flush();
    s.onEvent(ev(1, [hit('a1'), hit('a2')]));
    s.stop();
    expect(b.cancels).toEqual([1]);
    s.onEvent(ev(1, [], { outcome: 'cancelled', result: null, error: { kind: 'cancelled', message: '' }, note: null }));
    expect(s.stopped).toBe(true);
    expect(s.hits).toHaveLength(2);
    expect(s.error).toBeNull();
    s.close();
    expect(s.hits).toEqual([]);
    expect(s.pattern).toBe('');
    // Typing then clearing before the pause: nothing starts.
    s.type('z');
    s.type('');
    t.advance(DEBOUNCE_MS * 2);
    expect(b.starts).toHaveLength(1);
    expect(t.pending).toBe(0);
  });

  it('caps the results shown and reports more', async () => {
    const t = fakeTimers();
    const b = fakeBackend();
    const s = new SearchSession(b.backend, () => {}, t.timers, 5);
    s.type('x');
    t.advance(DEBOUNCE_MS);
    b.starts[0].resolve();
    await flush();
    s.onEvent(ev(1, [1, 2, 3].map((i) => hit(`f${i}`))));
    s.onEvent(ev(1, [4, 5, 6, 7].map((i) => hit(`f${i}`))));
    expect(s.hits).toHaveLength(5);
    expect(s.more).toBe(true);
    // The backend's own "more" also counts.
    s.close();
    s.type('y');
    t.advance(DEBOUNCE_MS);
    b.starts[1].resolve();
    await flush();
    s.onEvent(ev(2, [hit('y')], ok(true)));
    expect(s.more).toBe(true);
  });

  it('a failed start or search shows the error', async () => {
    const t = fakeTimers();
    const s = new SearchSession(
      { start: () => Promise.reject({ kind: 'not_found', message: 'gone' }), cancel: async () => true },
      () => {},
      t.timers,
    );
    s.type('a');
    t.advance(DEBOUNCE_MS);
    await flush();
    expect(s.error?.kind).toBe('not_found');
    expect(s.running).toBe(false);
  });
});
