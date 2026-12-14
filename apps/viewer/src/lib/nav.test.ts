// History, breadcrumbs and type-ahead: the navigation helpers.
import { describe, expect, it } from 'vitest';
import { History, MAX_HISTORY } from './history';
import { collapse, segments } from './breadcrumb';
import { TypeAhead, isTypeable } from './typeahead';

describe('History', () => {
  it('goes back and forward, remembering the selection of each place', () => {
    const h = new History({ dir: '', select: null });
    expect(h.canBack).toBe(false);
    h.select('a.txt');
    h.push({ dir: 'x', select: null });
    h.select('x1');
    h.push({ dir: 'x/y', select: 'deep.txt' });
    expect(h.back()).toEqual({ dir: 'x', select: 'x1' });
    expect(h.back()).toEqual({ dir: '', select: 'a.txt' });
    expect(h.back()).toBeNull();
    expect(h.canForward).toBe(true);
    expect(h.forward()).toEqual({ dir: 'x', select: 'x1' });
    expect(h.forward()).toEqual({ dir: 'x/y', select: 'deep.txt' });
    expect(h.forward()).toBeNull();
  });

  it('a new place drops the forward entries', () => {
    const h = new History({ dir: '', select: null });
    h.push({ dir: 'a', select: null });
    h.push({ dir: 'b', select: null });
    h.back();
    h.push({ dir: 'c', select: null });
    expect(h.canForward).toBe(false);
    expect(h.back()).toEqual({ dir: 'a', select: null });
  });

  it('the same directory again only updates the selection', () => {
    const h = new History({ dir: 'a', select: null });
    h.push({ dir: 'a', select: 'f' });
    expect(h.canBack).toBe(false);
    expect(h.current).toEqual({ dir: 'a', select: 'f' });
  });

  it('is bounded', () => {
    const h = new History({ dir: '', select: null });
    for (let i = 0; i < MAX_HISTORY * 2; i++) h.push({ dir: `d${i}`, select: null });
    let n = 0;
    while (h.back()) n++;
    expect(n).toBe(MAX_HISTORY - 1);
  });
});

describe('breadcrumbs', () => {
  it('splits a path into segments', () => {
    expect(segments('')).toEqual([{ name: '', path: '' }]);
    expect(segments('a/b/東京')).toEqual([
      { name: '', path: '' },
      { name: 'a', path: 'a' },
      { name: 'b', path: 'a/b' },
      { name: '東京', path: 'a/b/東京' },
    ]);
  });

  it('shows everything when it fits', () => {
    expect(collapse([50, 40, 40], 200, 20)).toEqual({ shown: [0, 1, 2], hidden: [] });
    expect(collapse([500], 100, 20)).toEqual({ shown: [0], hidden: [] });
    expect(collapse([300, 300], 100, 20)).toEqual({ shown: [0, 1], hidden: [] });
  });

  it('collapses the middle, keeping the root and as much of the tail as fits', () => {
    // root 50, then 6 segments of 40; room for root + more + 3 of the tail.
    const w = [50, 40, 40, 40, 40, 40, 40];
    expect(collapse(w, 50 + 20 + 120, 20)).toEqual({ shown: [0, 4, 5, 6], hidden: [1, 2, 3] });
    expect(collapse(w, 50 + 20 + 40, 20)).toEqual({ shown: [0, 6], hidden: [1, 2, 3, 4, 5] });
    // Even with no room the root and the last segment stay.
    expect(collapse(w, 10, 20)).toEqual({ shown: [0, 6], hidden: [1, 2, 3, 4, 5] });
    // A long name in the tail stops the tail there, it does not skip it.
    expect(collapse([50, 40, 40, 300, 40], 50 + 20 + 40 + 100, 20)).toEqual({ shown: [0, 4], hidden: [1, 2, 3] });
  });
});

describe('TypeAhead', () => {
  it('accumulates quickly typed characters and resets after a pause', () => {
    const ta = new TypeAhead(1000);
    expect(ta.type('t', 0)).toBe('t');
    expect(ta.type('i', 300)).toBe('ti');
    expect(ta.active(1200)).toBe(true);
    expect(ta.type('l', 1250)).toBe('til');
    expect(ta.active(2300)).toBe(false);
    expect(ta.type('x', 2300)).toBe('x');
    ta.reset();
    expect(ta.active(2300)).toBe(false);
    expect(ta.type('y', 2301)).toBe('y');
  });

  it('only plain characters type', () => {
    const k = (key: string, mods: Partial<{ metaKey: boolean; ctrlKey: boolean; altKey: boolean }> = {}) => ({
      key,
      metaKey: false,
      ctrlKey: false,
      altKey: false,
      ...mods,
    });
    expect(isTypeable(k('a'))).toBe(true);
    expect(isTypeable(k('東'))).toBe(true);
    expect(isTypeable(k('_'))).toBe(true);
    expect(isTypeable(k('ArrowDown'))).toBe(false);
    expect(isTypeable(k('Enter'))).toBe(false);
    expect(isTypeable(k('a', { metaKey: true }))).toBe(false);
    expect(isTypeable(k('c', { altKey: true }))).toBe(false);
  });
});
