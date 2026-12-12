// Incremental paging and virtual-scroll arithmetic for directory listings that may
// hold millions of entries. Plain TypeScript (no DOM) so it is unit-tested directly.
import type { AppError, Cursor, Entry, Page, SortedPage } from './api';
import { toAppError } from './api';

export type FetchPage = (after: Cursor | null, limit: number) => Promise<Page>;

/**
 * A directory listing read page by page through the backend's `next` cursor.
 *
 * Only a window of pages is kept (`keepPages`); a page that scrolled far away is
 * dropped and read again from its cursor if it comes back. The cursors themselves
 * (one small object per page) are all kept, which is what makes going back cheap.
 * The total is unknown until the last page arrives, so `count` grows as pages load.
 *
 * An *anchored* list starts in the middle of the directory (at an entry found by
 * type-ahead or a path jump): row 0 is that entry, and page 0 is fetched with a null
 * cursor, which the caller's `fetchPage` maps to "the page starting at the entry".
 * What lies before it is not shown; counting it would mean reading it.
 */
export class PagedList {
  readonly pageSize: number;
  readonly anchored: boolean;
  private readonly keepPages: number;
  private readonly fetchPage: FetchPage;
  private readonly onChange: () => void;
  private pages = new Map<number, Entry[]>();
  /** `cursors[i]` fetches page `i`; known for every page up to the frontier. */
  private cursors: (Cursor | null)[] = [null];
  private inflight = new Map<number, Promise<void>>();
  private known = 0;
  private disposed = false;
  done = false;
  error: AppError | null = null;

  constructor(
    fetchPage: FetchPage,
    opts: { pageSize?: number; keepPages?: number; onChange?: () => void; initial?: Page; anchored?: boolean } = {},
  ) {
    this.fetchPage = fetchPage;
    this.pageSize = opts.pageSize ?? 500;
    this.keepPages = Math.max(2, opts.keepPages ?? 8);
    this.onChange = opts.onChange ?? (() => {});
    this.anchored = opts.anchored ?? false;
    if (opts.initial) this.accept(0, opts.initial);
  }

  /** Rows known to exist (all of them once `done`). */
  get count(): number {
    return this.known;
  }

  /** Rows a list should reserve space for: one more than known while more may come,
   *  so that scrolling to the end shows a loading row and triggers the next page. */
  get displayCount(): number {
    return this.done || this.error ? this.known : this.known + 1;
  }

  get loadedPages(): number {
    return this.pages.size;
  }

  get loading(): boolean {
    return this.inflight.size > 0;
  }

  get(index: number): Entry | undefined {
    return this.pages.get(Math.floor(index / this.pageSize))?.[index % this.pageSize];
  }

  /** Loads the pages covering rows `first..=last` (as far as cursors are known) and
   *  drops pages outside the kept window around them. */
  ensure(first: number, last: number): Promise<void> {
    if (this.error) return Promise.resolve();
    const pf = Math.max(0, Math.floor(first / this.pageSize));
    const pl = Math.max(pf, Math.floor(Math.max(first, last) / this.pageSize));
    this.evict(pf, pl);
    const loads: Promise<void>[] = [];
    for (let p = pf; p <= pl && p < this.cursors.length; p++) {
      if (!this.pages.has(p)) loads.push(this.load(p));
    }
    return Promise.all(loads).then(() => {});
  }

  /** Keeps going until the end (or an error); for "jump to the last row". */
  async loadToEnd(): Promise<void> {
    while (!this.done && !this.error && !this.disposed) {
      const p = this.cursors.length - 1;
      this.evict(p, p);
      await this.load(p);
    }
  }

  retry(): void {
    this.error = null;
    this.onChange();
  }

  dispose(): void {
    this.disposed = true;
    this.pages.clear();
  }

  private evict(pf: number, pl: number): void {
    const span = pl - pf + 1;
    const margin = Math.max(0, Math.floor((this.keepPages - span) / 2));
    for (const p of [...this.pages.keys()]) {
      if (p < pf - margin || p > pl + margin) this.pages.delete(p);
    }
  }

  private load(p: number): Promise<void> {
    const running = this.inflight.get(p);
    if (running) return running;
    const cursor = this.cursors[p];
    const job = this.fetchPage(cursor, this.pageSize)
      .then((page) => {
        if (!this.disposed) this.accept(p, page);
      })
      .catch((e) => {
        if (!this.disposed) this.error = toAppError(e);
      })
      .finally(() => {
        this.inflight.delete(p);
        if (!this.disposed) this.onChange();
      });
    this.inflight.set(p, job);
    return job;
  }

  private accept(p: number, page: Page): void {
    this.pages.set(p, page.entries);
    if (page.next) {
      if (this.cursors.length === p + 1) this.cursors.push(page.next);
    } else {
      this.done = true;
    }
    this.known = Math.max(this.known, p * this.pageSize + page.entries.length);
  }

  /** Index of a loaded row equal to `e` (name and kind), or -1. */
  indexOf(e: Entry): number {
    for (const [p, rows] of this.pages) {
      const i = rows.findIndex((r) => r.name === e.name && r.kind === e.kind);
      if (i >= 0) return p * this.pageSize + i;
    }
    return -1;
  }
}

/**
 * A sorted directory, read by offset. Its size is known from the first page, and any
 * page can be read directly, so the scrollbar is exact at once. As with `PagedList`,
 * only a window of pages is kept.
 */
export class OffsetList {
  readonly pageSize: number;
  readonly anchored = false;
  private readonly keepPages: number;
  private readonly fetchPage: (offset: number, limit: number) => Promise<SortedPage | null>;
  private readonly onChange: () => void;
  private pages = new Map<number, Entry[]>();
  private inflight = new Map<number, Promise<void>>();
  private total = -1;
  private disposed = false;
  /** Folders come first; this many of them. */
  dirs = 0;
  error: AppError | null = null;

  constructor(
    fetchPage: (offset: number, limit: number) => Promise<SortedPage | null>,
    first: SortedPage,
    opts: { pageSize?: number; keepPages?: number; onChange?: () => void } = {},
  ) {
    this.fetchPage = fetchPage;
    this.pageSize = opts.pageSize ?? 500;
    this.keepPages = Math.max(2, opts.keepPages ?? 8);
    this.onChange = opts.onChange ?? (() => {});
    this.accept(0, first);
  }

  get count(): number {
    return this.total;
  }

  get displayCount(): number {
    return this.total;
  }

  get done(): boolean {
    return true;
  }

  get loadedPages(): number {
    return this.pages.size;
  }

  get(index: number): Entry | undefined {
    return this.pages.get(Math.floor(index / this.pageSize))?.[index % this.pageSize];
  }

  ensure(first: number, last: number): Promise<void> {
    if (this.error || this.total === 0) return Promise.resolve();
    const lastPage = Math.max(0, Math.ceil(this.total / this.pageSize) - 1);
    const pf = Math.min(lastPage, Math.max(0, Math.floor(first / this.pageSize)));
    const pl = Math.min(lastPage, Math.max(pf, Math.floor(Math.max(first, last) / this.pageSize)));
    const span = pl - pf + 1;
    const margin = Math.max(0, Math.floor((this.keepPages - span) / 2));
    for (const p of [...this.pages.keys()]) {
      if (p < pf - margin || p > pl + margin) this.pages.delete(p);
    }
    const loads: Promise<void>[] = [];
    for (let p = pf; p <= pl; p++) if (!this.pages.has(p)) loads.push(this.load(p));
    return Promise.all(loads).then(() => {});
  }

  retry(): void {
    this.error = null;
    this.onChange();
  }

  dispose(): void {
    this.disposed = true;
    this.pages.clear();
  }

  private load(p: number): Promise<void> {
    const running = this.inflight.get(p);
    if (running) return running;
    const job = this.fetchPage(p * this.pageSize, this.pageSize)
      .then((page) => {
        if (this.disposed) return;
        // The directory cannot change (archives are immutable); a null here means the
        // backend lost its snapshot and could not rebuild it, which is an error.
        if (!page) throw { kind: 'internal', message: 'sorted listing unavailable' };
        this.accept(p, page);
      })
      .catch((e) => {
        if (!this.disposed) this.error = toAppError(e);
      })
      .finally(() => {
        this.inflight.delete(p);
        if (!this.disposed) this.onChange();
      });
    this.inflight.set(p, job);
    return job;
  }

  private accept(p: number, page: SortedPage): void {
    this.pages.set(p, page.entries);
    this.total = page.total;
    this.dirs = page.dirs;
  }
}

/** What the list component reads rows from: either kind of list. */
export type RowSource = PagedList | OffsetList;

/** Element heights beyond this are unreliable (engines clamp layout sizes around
 *  2^25 px); taller lists map the scrollbar proportionally onto the rows instead. */
export const MAX_SCROLL_HEIGHT = 10_000_000;

export interface Layout {
  /** Height of the scrollable content. */
  height: number;
  /** First row to render. */
  first: number;
  /** Content y of that row's top edge. */
  offset: number;
}

function scaledMax(rows: number, rowHeight: number, viewport: number) {
  const maxScroll = Math.max(1, MAX_SCROLL_HEIGHT - viewport);
  const maxPos = Math.max(0, rows - viewport / rowHeight);
  return { maxScroll, maxPos };
}

export function layout(rows: number, rowHeight: number, viewport: number, scrollTop: number): Layout {
  const natural = rows * rowHeight;
  if (natural <= MAX_SCROLL_HEIGHT) {
    const first = Math.min(Math.max(0, Math.floor(scrollTop / rowHeight)), Math.max(0, rows - 1));
    return { height: natural, first, offset: first * rowHeight };
  }
  const { maxScroll, maxPos } = scaledMax(rows, rowHeight, viewport);
  const pos = (Math.min(Math.max(scrollTop, 0), maxScroll) / maxScroll) * maxPos;
  const first = Math.floor(pos);
  return { height: MAX_SCROLL_HEIGHT, first, offset: scrollTop - (pos - first) * rowHeight };
}

/** The scrollTop that puts row position `pos` (fractional rows) at the top. */
export function scrollTopFor(pos: number, rows: number, rowHeight: number, viewport: number): number {
  if (rows * rowHeight <= MAX_SCROLL_HEIGHT) return Math.max(0, pos * rowHeight);
  const { maxScroll, maxPos } = scaledMax(rows, rowHeight, viewport);
  return maxPos === 0 ? 0 : (Math.min(Math.max(pos, 0), maxPos) / maxPos) * maxScroll;
}

/** A scrollTop that makes row `index` fully visible, or null if it already is. */
export function revealScrollTop(
  index: number,
  rows: number,
  rowHeight: number,
  viewport: number,
  scrollTop: number,
): number | null {
  const l = layout(rows, rowHeight, viewport, scrollTop);
  // Content y of the row, relative to the viewport's top.
  const top = l.offset + (index - l.first) * rowHeight - scrollTop;
  if (top >= 0 && top + rowHeight <= viewport) return null;
  const visible = Math.max(1, Math.floor(viewport / rowHeight));
  return scrollTopFor(top < 0 ? index : index - visible + 1, rows, rowHeight, viewport);
}
