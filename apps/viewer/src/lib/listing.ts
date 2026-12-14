// One directory as the list shows it. A directory of at most SORT_LIMIT entries is
// sorted by the backend and read by offset (`OffsetList`); a bigger one is read in key
// order, folders first, by cursor (`PagedList`). Which one it is, is only known after
// asking: the first sorted page doubles as the probe.
import { toAppError, type AppError, type Entry, type Located, type Page, type Sort, type SortedPage } from './api';
import { OffsetList, PagedList, type RowSource } from './paging';

export interface ListingBackend {
  listSorted(sort: Sort, offset: number, limit: number): Promise<SortedPage | null>;
  listDir(after: Page['next'], limit: number): Promise<Page>;
  locate(sort: Sort | null, query: string, exact: boolean, limit: number): Promise<Located | null>;
}

export type ListingMode = 'probing' | 'sorted' | 'key';

export class DirListing {
  mode: ListingMode = 'probing';
  private source: RowSource | null = null;
  private probeError: AppError | null = null;
  private disposed = false;
  private started: Promise<void> | null = null;

  constructor(
    private readonly backend: ListingBackend,
    readonly sort: Sort,
    private readonly opts: { pageSize: number; keepPages: number; onChange: () => void },
  ) {}

  /** Reads the first page and settles the mode. */
  start(): Promise<void> {
    this.started = this.probe();
    return this.started;
  }

  /** Settles once the first page has been answered or has failed (keys pressed before
   *  then wait for it; the mode may still be 'probing' after a failure). */
  settled(): Promise<void> {
    return this.started ?? Promise.resolve();
  }

  private async probe(): Promise<void> {
    this.probeError = null;
    try {
      const first = await this.backend.listSorted(this.sort, 0, this.opts.pageSize);
      if (this.disposed) return;
      if (first) {
        this.mode = 'sorted';
        this.source = new OffsetList((o, n) => this.backend.listSorted(this.sort, o, n), first, this.opts);
      } else {
        this.mode = 'key';
        this.source = this.keyList(null);
        await this.source.ensure(0, 0);
      }
    } catch (e) {
      if (!this.disposed) this.probeError = toAppError(e);
    } finally {
      if (!this.disposed) this.opts.onChange();
    }
  }

  private keyList(anchor: Page | null): PagedList {
    const hit = anchor?.entries[0];
    const fetch = (after: Page['next'], limit: number): Promise<Page> => {
      if (after || !hit) return this.backend.listDir(after, limit);
      // Page 0 of an anchored list: the page starting at the entry, again.
      return this.backend.locate(null, hit.name, true, limit).then((l) => l?.page ?? { entries: [], next: null });
    };
    return new PagedList(fetch, { ...this.opts, initial: anchor ?? undefined, anchored: anchor !== null });
  }

  get count(): number {
    return this.source?.count ?? 0;
  }

  get displayCount(): number {
    return this.source ? this.source.displayCount : this.probeError ? 0 : 1;
  }

  get done(): boolean {
    return this.source?.done ?? false;
  }

  get error(): AppError | null {
    return this.probeError ?? this.source?.error ?? null;
  }

  /** Whether row 0 is not the start of the directory (key order, after a jump). */
  get anchored(): boolean {
    return this.source?.anchored ?? false;
  }

  /** Folders at the top (known exactly only for a sorted directory). */
  get dirs(): number | null {
    return this.source instanceof OffsetList ? this.source.dirs : null;
  }

  get(i: number): Entry | undefined {
    return this.source?.get(i);
  }

  ensure(first: number, last: number): Promise<void> {
    return this.source?.ensure(first, last) ?? Promise.resolve();
  }

  retry(): void {
    if (!this.source) {
      void this.start();
      return;
    }
    this.source.retry();
  }

  dispose(): void {
    this.disposed = true;
    this.source?.dispose();
  }

  /**
   * Row of the first entry starting with `query` (or named `query` when `exact`), or
   * null. In key order, an entry that is not among the loaded rows re-anchors the list
   * at it (row 0), since its position could only be had by counting what precedes it.
   */
  async find(query: string, exact: boolean): Promise<number | null> {
    // Typed before the first page arrived: answer once it has.
    if (this.mode === 'probing') await this.settled();
    if (this.mode === 'probing' || !this.source) return null;
    const sorted = this.mode === 'sorted';
    const found = await this.backend.locate(sorted ? this.sort : null, query, exact, this.opts.pageSize);
    if (this.disposed || !found) return null;
    if (found.index !== null) return found.index;
    const page = found.page;
    const hit = page?.entries[0];
    if (!page || !hit) return null;
    const known = this.source instanceof PagedList ? this.source.indexOf(hit) : -1;
    if (known >= 0) return known;
    this.source.dispose();
    this.source = this.keyList(page);
    this.opts.onChange();
    return 0;
  }

  /** Back to the start of a key-order directory after an anchored jump. */
  unanchor(): void {
    if (!this.anchored) return;
    this.source?.dispose();
    this.source = this.keyList(null);
    this.opts.onChange();
  }
}
