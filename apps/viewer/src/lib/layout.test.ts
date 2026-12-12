import { describe, expect, it } from 'vitest';
import {
  COLLAPSE_AT,
  DEFAULT_LAYOUT,
  MIN,
  SPLITTER,
  applyDrag,
  dragTo,
  fit,
  resetSplitter,
  sanitizeLayout,
  toggleSplitter,
} from './layout';

const L = DEFAULT_LAYOUT;

describe('dragTo', () => {
  it('clamps to the minimum and the maximum', () => {
    expect(dragTo(300, 160, 500, 264)).toEqual({ size: 300, collapsed: false });
    expect(dragTo(120, 160, 500, 264)).toEqual({ size: 160, collapsed: false });
    expect(dragTo(900, 160, 500, 264)).toEqual({ size: 500, collapsed: false });
    // A max below the min (tiny window) still yields the min, never less.
    expect(dragTo(300, 160, 100, 264)).toEqual({ size: 160, collapsed: false });
  });

  it('collapses below the snap threshold and keeps the stored size', () => {
    const edge = 160 * COLLAPSE_AT;
    expect(dragTo(edge - 1, 160, 500, 264)).toEqual({ size: 264, collapsed: true });
    expect(dragTo(edge, 160, 500, 264)).toEqual({ size: 160, collapsed: false });
    expect(dragTo(-50, 160, 500, 264).collapsed).toBe(true);
  });
});

describe('fit', () => {
  it('shows the stored sizes when there is room', () => {
    const f = fit(1200, 700, L);
    expect(f.tree).toBe(264);
    expect(f.bottom).toBe(300);
    expect(f.preview).toBe(300);
    expect(f.details).toBe(272);
    expect(f.maxTree).toBe(1200 - MIN.listWidth - SPLITTER);
  });

  it('gives the list priority when the window shrinks', () => {
    // Narrow: the tree gives up space down to its minimum, then disappears.
    let f = fit(MIN.listWidth + SPLITTER + 200, 700, L);
    expect(f.tree).toBe(200);
    f = fit(MIN.listWidth + SPLITTER + 100, 700, L);
    expect(f.tree).toBe(0);
    // The list always keeps its minimum width.
    for (const w of [400, 500, 760, 1000]) {
      const g = fit(w, 700, L);
      const list = w - (g.tree > 0 ? g.tree + SPLITTER : 0);
      expect(list).toBeGreaterThanOrEqual(MIN.listWidth);
    }
    // Short: the bottom row shrinks, then disappears; the list keeps its minimum height.
    f = fit(1200, MIN.listHeight + SPLITTER + 150, L);
    expect(f.bottom).toBe(150);
    f = fit(1200, MIN.listHeight + SPLITTER + 50, L);
    expect(f.bottom).toBe(0);
    expect(f.preview).toBe(0);
    expect(f.details).toBe(0);
    // The details pane yields to the preview's minimum width.
    f = fit(MIN.tree + SPLITTER + MIN.previewWidth + SPLITTER + 230, 700, { ...L, treeWidth: MIN.tree });
    expect(f.details).toBe(230);
    f = fit(MIN.tree + SPLITTER + MIN.previewWidth + SPLITTER + 150, 700, { ...L, treeWidth: MIN.tree });
    expect(f.details).toBe(0);
  });

  it('restores the stored sizes when the window grows again', () => {
    const small = fit(560, 400, L);
    expect(small.tree).toBeLessThan(264);
    const big = fit(1400, 900, L);
    expect([big.tree, big.bottom, big.details]).toEqual([264, 300, 272]);
  });

  it('hidden panes take no space; details alone fill the bottom row', () => {
    let f = fit(1200, 700, { ...L, treeHidden: true });
    expect(f.tree).toBe(0);
    f = fit(1200, 700, { ...L, previewHidden: true });
    expect(f.preview).toBe(0);
    expect(f.bottom).toBe(300);
    expect(f.details).toBe(1200 - 264 - SPLITTER);
    f = fit(1200, 700, { ...L, previewHidden: true, detailsHidden: true });
    expect(f.bottom).toBe(0);
  });

  it('stored sizes below the minimum show at the minimum', () => {
    const f = fit(1200, 700, { ...L, treeWidth: 10, previewHeight: 5, detailsWidth: 1 });
    expect([f.tree, f.bottom, f.details]).toEqual([MIN.tree, MIN.preview, MIN.details]);
  });
});

describe('splitters', () => {
  const f = fit(1200, 700, L);

  it('drags and collapses each pane', () => {
    expect(applyDrag(L, 'tree', 400, f)).toMatchObject({ treeWidth: 400, treeHidden: false });
    expect(applyDrag(L, 'tree', 10, f)).toMatchObject({ treeWidth: 264, treeHidden: true });
    expect(applyDrag(L, 'details', 350, f)).toMatchObject({ detailsWidth: 350, detailsHidden: false });
    expect(applyDrag(L, 'details', 20, f)).toMatchObject({ detailsHidden: true });
    const c = applyDrag(L, 'bottom', 5, f);
    expect(c).toMatchObject({ previewHeight: 300, previewHidden: true, detailsHidden: true });
    // Dragging the collapsed row out shows both again.
    expect(applyDrag(c, 'bottom', 200, fit(1200, 700, c))).toMatchObject({
      previewHeight: 200,
      previewHidden: false,
      detailsHidden: false,
    });
    // A details pane hidden on its own stays hidden when the preview is resized.
    const d = { ...L, detailsHidden: true };
    expect(applyDrag(d, 'bottom', 250, fit(1200, 700, d))).toMatchObject({ detailsHidden: true });
    // Never larger than the window allows.
    expect(applyDrag(L, 'bottom', 5000, f).previewHeight).toBe(f.maxBottom);
  });

  it('resets and toggles', () => {
    const moved = { ...L, treeWidth: 500, treeHidden: true, previewHeight: 90 };
    expect(resetSplitter(moved, 'tree')).toMatchObject({ treeWidth: 264, treeHidden: false });
    expect(resetSplitter(moved, 'bottom')).toMatchObject({ previewHeight: 300, previewHidden: false });
    expect(toggleSplitter(L, 'tree').treeHidden).toBe(true);
    expect(toggleSplitter(toggleSplitter(L, 'bottom'), 'bottom')).toEqual(L);
    expect(toggleSplitter(L, 'details').detailsHidden).toBe(true);
  });
});

describe('sanitizeLayout', () => {
  it('fills defaults for missing or odd values', () => {
    expect(sanitizeLayout(null)).toEqual(L);
    expect(sanitizeLayout({ treeWidth: -1, previewHeight: NaN, detailsHidden: true })).toEqual({
      ...L,
      detailsHidden: true,
    });
    expect(sanitizeLayout({ treeWidth: '300' as unknown as number }).treeWidth).toBe(264);
  });
});
