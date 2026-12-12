// Pane sizes: what the splitters store, and what actually fits in the window.
//
// Sizes are stored in CSS pixels (see src-tauri/src/settings.rs for why) and are the
// user's intent. `fit` turns them into what is shown for the current window: the list
// keeps priority, so when space runs out the other panes shrink to their minimum and
// then disappear for as long as the window is that small, without the stored sizes
// changing. Plain functions, unit-tested; components only apply the result as CSS
// variables.
import type { LayoutSettings } from './api';

export const DEFAULT_LAYOUT: LayoutSettings = {
  treeWidth: 264,
  previewHeight: 300,
  detailsWidth: 272,
  treeHidden: false,
  previewHidden: false,
  detailsHidden: false,
  infoOpen: false,
};

/** Smallest useful size of each pane (px). */
export const MIN = {
  tree: 160,
  listWidth: 300,
  listHeight: 140,
  preview: 120,
  previewWidth: 220,
  details: 200,
} as const;

/** Width (or height) of a splitter's hit area that takes up layout space. */
export const SPLITTER = 1;

/** Dragging a pane below this fraction of its minimum collapses it. */
export const COLLAPSE_AT = 0.5;

/** Arrow-key steps for a focused splitter. */
export const STEP = 16;
export const BIG_STEP = 64;

export interface DragResult {
  /** The size to store (unchanged when collapsed, so restoring brings it back). */
  size: number;
  collapsed: boolean;
}

/**
 * A pane dragged to `raw` px. Below `min * COLLAPSE_AT` it collapses (the snap); between
 * that and `min` it stays at `min`, so the pane never shows uselessly small. `max` is
 * what the window allows right now.
 */
export function dragTo(raw: number, min: number, max: number, previous: number): DragResult {
  if (raw < min * COLLAPSE_AT) return { size: previous, collapsed: true };
  return { size: clamp(raw, min, Math.max(min, max)), collapsed: false };
}

export function clamp(x: number, lo: number, hi: number): number {
  return Math.min(Math.max(x, lo), hi);
}

export interface Fitted {
  /** Shown sizes in px; 0 means the pane is not shown. */
  tree: number;
  preview: number;
  details: number;
  /** Whether the bottom row (preview and/or details) is shown. */
  bottom: number;
  /** Largest size each splitter may take now (for dragging and aria-valuemax). */
  maxTree: number;
  maxBottom: number;
  maxDetails: number;
}

/**
 * What fits in a `width` × `height` content area (below the toolbar). Layout:
 * `tree | [ list / [ preview | details ] ]`. The bottom row is shown when the preview or
 * the details pane is; when only the details pane is, it takes the row's full width.
 */
export function fit(width: number, height: number, l: LayoutSettings): Fitted {
  const maxTree = Math.max(0, width - MIN.listWidth - SPLITTER);
  let tree = 0;
  if (!l.treeHidden) {
    tree = Math.min(Math.max(l.treeWidth, MIN.tree), maxTree);
    if (tree < MIN.tree) tree = 0;
  }
  const right = width - (tree > 0 ? tree + SPLITTER : 0);

  const maxBottom = Math.max(0, height - MIN.listHeight - SPLITTER);
  const wantsBottom = !l.previewHidden || !l.detailsHidden;
  let bottom = 0;
  if (wantsBottom) {
    bottom = Math.min(Math.max(l.previewHeight, MIN.preview), maxBottom);
    if (bottom < MIN.preview) bottom = 0;
  }

  let preview = 0;
  let details = 0;
  const maxDetails = Math.max(0, right - MIN.previewWidth - SPLITTER);
  if (bottom > 0) {
    if (!l.previewHidden) preview = bottom;
    if (!l.detailsHidden) {
      if (l.previewHidden) {
        details = right;
      } else {
        details = Math.min(Math.max(l.detailsWidth, MIN.details), maxDetails);
        if (details < MIN.details) details = 0;
      }
    }
  }
  return { tree, preview, details, bottom, maxTree, maxBottom, maxDetails };
}

/** Which pane each splitter sizes, and how a pointer delta grows it. */
export type SplitterId = 'tree' | 'bottom' | 'details';

/**
 * Applies a drag of splitter `id` to `l`: `raw` is the size the pointer asks for.
 * Collapsing hides the pane(s) the splitter governs; dragging a collapsed one out shows
 * them again.
 */
export function applyDrag(l: LayoutSettings, id: SplitterId, raw: number, f: Fitted): LayoutSettings {
  switch (id) {
    case 'tree': {
      const r = dragTo(raw, MIN.tree, f.maxTree, l.treeWidth);
      return { ...l, treeWidth: r.size, treeHidden: r.collapsed };
    }
    case 'bottom': {
      const r = dragTo(raw, MIN.preview, f.maxBottom, l.previewHeight);
      // The bottom row holds both panes: collapsing it hides both, bringing it back shows
      // the preview (and the details pane, unless that was hidden on its own before).
      if (r.collapsed) return { ...l, previewHeight: r.size, previewHidden: true, detailsHidden: true };
      const wasCollapsed = l.previewHidden && l.detailsHidden;
      return {
        ...l,
        previewHeight: r.size,
        previewHidden: false,
        detailsHidden: wasCollapsed ? false : l.detailsHidden,
      };
    }
    case 'details': {
      const r = dragTo(raw, MIN.details, f.maxDetails, l.detailsWidth);
      return { ...l, detailsWidth: r.size, detailsHidden: r.collapsed };
    }
  }
}

/** The size a splitter shows now (0 when collapsed). */
export function shownSize(id: SplitterId, f: Fitted): number {
  return id === 'tree' ? f.tree : id === 'bottom' ? f.bottom : f.details;
}

/** Double-click: back to the default size, and shown. */
export function resetSplitter(l: LayoutSettings, id: SplitterId): LayoutSettings {
  const d = DEFAULT_LAYOUT;
  switch (id) {
    case 'tree':
      return { ...l, treeWidth: d.treeWidth, treeHidden: false };
    case 'bottom':
      return { ...l, previewHeight: d.previewHeight, previewHidden: false, detailsHidden: false };
    case 'details':
      return { ...l, detailsWidth: d.detailsWidth, detailsHidden: false };
  }
}

/** Enter on a focused splitter (WAI-ARIA window splitter): collapse, or restore. */
export function toggleSplitter(l: LayoutSettings, id: SplitterId): LayoutSettings {
  switch (id) {
    case 'tree':
      return { ...l, treeHidden: !l.treeHidden };
    case 'bottom': {
      const hidden = l.previewHidden && l.detailsHidden;
      return { ...l, previewHidden: !hidden, detailsHidden: !hidden };
    }
    case 'details':
      return { ...l, detailsHidden: !l.detailsHidden };
  }
}

/** Settings from storage, with anything missing or odd replaced by the default. */
export function sanitizeLayout(x: Partial<LayoutSettings> | null | undefined): LayoutSettings {
  const d = DEFAULT_LAYOUT;
  const num = (v: unknown, def: number) => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : def);
  const bool = (v: unknown, def: boolean) => (typeof v === 'boolean' ? v : def);
  return {
    treeWidth: num(x?.treeWidth, d.treeWidth),
    previewHeight: num(x?.previewHeight, d.previewHeight),
    detailsWidth: num(x?.detailsWidth, d.detailsWidth),
    treeHidden: bool(x?.treeHidden, d.treeHidden),
    previewHidden: bool(x?.previewHidden, d.previewHidden),
    detailsHidden: bool(x?.detailsHidden, d.detailsHidden),
    infoOpen: bool(x?.infoOpen, d.infoOpen),
  };
}
