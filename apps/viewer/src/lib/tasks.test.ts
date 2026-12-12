import { describe, expect, it } from 'vitest';
import type { TaskEvent } from './api';
import { dismissTask, extractNote, formatElapsed, fraction, middleTruncate, reduceTasks, type TaskView } from './tasks';

function ev(id: number, kind: TaskEvent['kind'], files: number, end: TaskEvent['end'] = null): TaskEvent {
  return {
    id,
    kind,
    archive: 1,
    progress: { files, bytes: files * 10, totalFiles: 100, path: `p/${files}` },
    elapsedMs: files,
    hits: [],
    end,
  };
}

const ok = { outcome: 'ok' as const, result: { files: 3 }, error: null, note: null };

describe('reduceTasks', () => {
  it('adds, updates and ends a task; later events are ignored', () => {
    let s: TaskView[] = [];
    s = reduceTasks(s, ev(1, 'verify', 0));
    expect(s).toHaveLength(1);
    s = reduceTasks(s, ev(1, 'verify', 40));
    expect(s[0].progress.files).toBe(40);
    s = reduceTasks(s, ev(1, 'verify', 100, ok));
    expect(s[0].end?.outcome).toBe('ok');
    s = reduceTasks(s, ev(1, 'verify', 5));
    expect(s[0].progress.files).toBe(100);
  });

  it('keeps one line per kind, in a fixed order, and ignores searches', () => {
    let s: TaskView[] = [];
    s = reduceTasks(s, ev(1, 'extract', 0));
    s = reduceTasks(s, ev(2, 'pack', 0));
    s = reduceTasks(s, ev(3, 'search', 0));
    expect(s.map((t) => t.kind)).toEqual(['pack', 'extract']);
    s = reduceTasks(s, ev(2, 'pack', 9, ok));
    s = reduceTasks(s, ev(4, 'pack', 0));
    expect(s.map((t) => t.id)).toEqual([4, 1]);
  });

  it('the first event can be the last (a task that ends at once)', () => {
    const s = reduceTasks([], ev(7, 'pack', 0, { outcome: 'failed', result: null, error: { kind: 'exists', message: 'x' }, note: null }));
    expect(s[0].end?.error?.kind).toBe('exists');
  });

  it('dismisses only finished tasks', () => {
    let s = reduceTasks([], ev(1, 'pack', 0));
    s = reduceTasks(s, ev(2, 'verify', 1, ok));
    expect(dismissTask(s, 1)).toHaveLength(2);
    expect(dismissTask(s, 2).map((t) => t.id)).toEqual([1]);
  });
});

describe('helpers', () => {
  it('fraction is null without a total and clamped with one', () => {
    expect(fraction({ files: 5, bytes: 0, totalFiles: null, path: '' })).toBeNull();
    expect(fraction({ files: 5, bytes: 0, totalFiles: 0, path: '' })).toBeNull();
    expect(fraction({ files: 5, bytes: 0, totalFiles: 10, path: '' })).toBe(0.5);
    // A source tree that grew while packing: never past the end.
    expect(fraction({ files: 12, bytes: 0, totalFiles: 10, path: '' })).toBe(1);
  });

  it('middleTruncate keeps both ends and whole characters', () => {
    expect(middleTruncate('short', 10)).toBe('short');
    expect(middleTruncate('abcdefghij', 5)).toBe('ab…ij');
    expect(middleTruncate('地図/東京都/千代田区/丸の内.png', 11)).toBe('地図/東京…内.png');
    expect([...middleTruncate('😀'.repeat(20), 7)]).toHaveLength(7);
    expect(middleTruncate('abc', 1)).toBe('…');
  });

  it('formatElapsed', () => {
    expect(formatElapsed(0)).toBe('0.0');
    expect(formatElapsed(12_345)).toBe('12.3');
    expect(formatElapsed(125_000)).toBe('2:05');
  });

  it('extractNote reads the cleanup outcome', () => {
    let s = reduceTasks([], ev(1, 'extract', 0));
    s = reduceTasks(
      s,
      ev(1, 'extract', 3, {
        outcome: 'cancelled',
        result: null,
        error: { kind: 'cancelled', message: 'cancelled' },
        note: { out: '/x/out', cleanup: 'removed' },
      }),
    );
    expect(extractNote(s[0])).toEqual({ out: '/x/out', cleanup: 'removed', detail: undefined });
  });
});
