<script lang="ts">
  import { untrack } from 'svelte';
  import { api, SORT_LIMIT, type ArchiveId, type Entry, type Sort, type SortKey } from '../lib/api';
  import { DirListing } from '../lib/listing';
  import { layout, revealScrollTop } from '../lib/paging';
  import { extensionOf } from '../lib/paths';
  import { int, size } from '../lib/format';
  import { TypeAhead, isTypeable } from '../lib/typeahead';
  import { t } from '../lib/strings';
  import Icon from './Icon.svelte';

  let {
    id,
    dir,
    sort,
    selectRequest = null,
    onselect,
    onopendir,
    onup,
    onsort,
    oncontext,
    onquicklook,
  }: {
    id: ArchiveId;
    dir: string;
    sort: Sort;
    /** Select the entry with this name once the listing is there (history, path jumps,
     *  restore). A new object for every request, so the same name can be asked again. */
    selectRequest?: { name: string } | null;
    onselect: (entry: Entry | null) => void;
    onopendir: (entry: Entry) => void;
    onup: () => void;
    onsort: (sort: Sort) => void;
    /** Context menu for the selected entry at a viewport position. */
    oncontext: (entry: Entry, x: number, y: number) => void;
    onquicklook: () => void;
  } = $props();

  const ROW = 28;
  // Pages of 500 with 6 kept: at most 3,000 entries in memory, whatever the directory.
  const PAGE = 500;
  const KEEP = 6;

  let version = $state(0);
  let scroller: HTMLDivElement | undefined = $state();
  let scrollTop = $state(0);
  let viewport = $state(400);
  let selected = $state(-1);
  let miss = $state<string | null>(null);
  let missTimer: ReturnType<typeof setTimeout> | undefined;
  let findSeq = 0;
  const typeAhead = new TypeAhead();
  /** Keys that move the selection (the others need a selection or no listing at all). */
  const MOVES = new Set(['ArrowDown', 'ArrowUp', 'PageDown', 'PageUp', 'Home', 'End']);

  // Read the props here: a new directory or order is a new listing.
  const listing = $derived.by(() => {
    const archive = id;
    const path = dir;
    const order = sort;
    return new DirListing(
      {
        listSorted: (s, offset, limit) => api.listSorted(archive, path, s, offset, limit),
        listDir: (after, limit) => api.listDir(archive, path, after, limit, false),
        locate: (s, query, exact, limit) => api.locate(archive, path, s, query, exact, limit),
      },
      order,
      { pageSize: PAGE, keepPages: KEEP, onChange: () => version++ },
    );
  });

  // A new listing: fresh scroll position; the selection is kept by name across a
  // re-sort (same directory), dropped on a directory change.
  let shownKey: string | null = null;
  /** Name of the selected entry (the index means nothing in another listing). */
  let selectedName: string | null = null;
  $effect(() => {
    const l = listing;
    untrack(() => {
      const key = `${id}\0${dir}`;
      const keep = shownKey === key ? selectedName : null;
      shownKey = key;
      selectedName = null;
      selected = -1;
      scrollTop = 0;
      if (scroller) scroller.scrollTop = 0;
      typeAhead.reset();
      l.start().then(() => {
        if (keep !== null && l === listing) select(keep, true);
      });
    });
    return () => l.dispose();
  });

  // Requests from outside (history, path bar, restore), once the mode is known.
  let handled: object | null = null;
  $effect(() => {
    const r = selectRequest;
    const l = listing;
    void version;
    if (!r || l.mode === 'probing' || handled === r) return;
    handled = r;
    untrack(() => select(r.name, true));
  });

  /** Finds `query` (a prefix, or a name when `exact`) and selects it, or reports a miss. */
  async function select(query: string, exact: boolean): Promise<boolean> {
    const seq = ++findSeq;
    const l = listing;
    let i: number | null = null;
    try {
      i = await l.find(query, exact);
    } catch {
      i = null;
    }
    if (seq !== findSeq || l !== listing) return false;
    if (i === null) {
      if (!exact) showMiss(query);
      return false;
    }
    await l.ensure(i, i);
    if (l !== listing) return false;
    move(i);
    return true;
  }

  function showMiss(q: string) {
    miss = q;
    clearTimeout(missTimer);
    missTimer = setTimeout(() => (miss = null), 1500);
  }

  const lay = $derived.by(() => {
    void version;
    return layout(listing.displayCount, ROW, viewport, scrollTop);
  });
  const visible = $derived(Math.ceil(viewport / ROW) + 2);
  const rows = $derived.by(() => {
    void version;
    const out: { index: number; entry: Entry | undefined }[] = [];
    const end = Math.min(listing.displayCount, lay.first + visible);
    for (let i = lay.first; i < end; i++) out.push({ index: i, entry: listing.get(i) });
    return out;
  });

  $effect(() => {
    void version;
    listing.ensure(lay.first, lay.first + visible);
  });

  const countText = $derived.by(() => {
    void version;
    const n = listing.count;
    if (listing.anchored) return t.anchoredCount(int(n));
    return listing.done ? t.count(int(n)) : n > 0 ? t.countAtLeast(int(n)) : '';
  });
  // The listing is a plain object; `version` is what makes its state reactive here.
  const st = $derived.by(() => {
    void version;
    const l = listing;
    return { mode: l.mode, anchored: l.anchored, done: l.done, count: l.count, error: l.error };
  });
  const sortable = $derived(st.mode === 'sorted');
  const keyOrder = $derived(st.mode === 'key');

  export function current(): Entry | null {
    return selected >= 0 ? (listing.get(selected) ?? null) : null;
  }

  export function focus() {
    scroller?.focus();
  }

  /** Moves to the next (+1) or previous (-1) file for Quick Look. Folders come first,
   *  so the files are one run: the neighbour is a file or there is none. */
  export async function stepFile(delta: 1 | -1): Promise<boolean> {
    const l = listing;
    const j = selected + delta;
    if (selected < 0 || j < 0) return false;
    await l.ensure(j, j);
    const e = l.get(j);
    if (l !== listing || !e || e.kind !== 'file') return false;
    move(j);
    return true;
  }

  function move(i: number) {
    if (listing.count === 0) return;
    i = Math.max(0, Math.min(i, listing.count - 1));
    selected = i;
    const e = listing.get(i) ?? null;
    selectedName = e?.name ?? null;
    onselect(e);
    const st = revealScrollTop(i, listing.displayCount, ROW, viewport, scrollTop);
    if (st !== null && scroller) {
      scroller.scrollTop = st;
      scrollTop = scroller.scrollTop;
    }
  }

  function activate(e: Entry | undefined) {
    if (e?.kind === 'dir') onopendir(e);
  }

  function rowRect(i: number) {
    return scroller?.querySelector(`#row-${i}`)?.getBoundingClientRect() ?? scroller?.getBoundingClientRect();
  }

  function onkeydown(ev: KeyboardEvent) {
    const now = performance.now();
    if (ev.key === ' ' && !typeAhead.active(now) && !ev.metaKey && !ev.ctrlKey && !ev.altKey) {
      ev.preventDefault();
      if (current()?.kind === 'file') onquicklook();
      return;
    }
    if (isTypeable(ev) && !ev.isComposing) {
      ev.preventDefault();
      void select(typeAhead.type(ev.key, now), false);
      return;
    }
    if (ev.key === 'ContextMenu' || (ev.key === 'F10' && ev.shiftKey)) {
      const e = current();
      if (e) {
        ev.preventDefault();
        const r = rowRect(selected);
        if (r) oncontext(e, r.left + 24, r.bottom);
      }
      return;
    }
    const page = Math.max(1, Math.floor(viewport / ROW) - 1);
    const keys: Record<string, () => void> = {
      ArrowDown: () => move(selected + 1),
      ArrowUp: () => move(selected < 0 ? 0 : selected - 1),
      PageDown: () => move(selected + page),
      PageUp: () => move(selected - page),
      Home: () => {
        // In an anchored list, Home goes to the real start of the directory.
        if (listing.anchored) {
          listing.unanchor();
          selected = -1;
          if (scroller) scroller.scrollTop = 0;
          scrollTop = 0;
          listing.ensure(0, 0).then(() => move(0));
        } else move(0);
      },
      End: () => move(listing.count - 1),
      Enter: () => activate(listing.get(selected)),
      Backspace: () => onup(),
    };
    const k = keys[ev.key];
    if (k && !ev.metaKey && !ev.ctrlKey && !ev.altKey) {
      ev.preventDefault();
      typeAhead.reset();
      const l = listing;
      if (MOVES.has(ev.key) && l.mode === 'probing') {
        // Pressed before the first page arrived: act once it has, as type-ahead does.
        // Each key waits on the same promise, so several run in the order pressed; one
        // meant for a listing that has since been replaced is dropped, and after a
        // failure there are no rows, so `move` does nothing.
        void l.settled().then(() => {
          if (l === listing) k();
        });
      } else k();
    } else if (ev.key === 'ArrowUp' && ev.metaKey) {
      // Finder's "enclosing folder".
      ev.preventDefault();
      onup();
    } else if (ev.key === 'ArrowDown' && ev.metaKey) {
      ev.preventDefault();
      activate(listing.get(selected));
    }
  }

  function headerClick(key: SortKey) {
    if (!sortable) return;
    onsort(key === sort.key ? { key, desc: !sort.desc } : { key, desc: false });
  }

  const ariaSort = (key: SortKey) =>
    sortable && sort.key === key ? (sort.desc ? 'descending' : 'ascending') : sortable ? 'none' : undefined;

  function kindLabel(e: Entry): string {
    if (e.kind === 'dir') return t.kindDir;
    const ext = extensionOf(e.name);
    return ext ? t.kindExt(ext.toUpperCase()) : t.kindFile;
  }

  function contextAt(ev: MouseEvent, index: number) {
    ev.preventDefault();
    move(index);
    const e = listing.get(index);
    if (e) oncontext(e, ev.clientX, ev.clientY);
  }

  function fromStart() {
    listing.unanchor();
    selected = -1;
    if (scroller) scroller.scrollTop = 0;
    scrollTop = 0;
    scroller?.focus();
  }
</script>

<div class="list">
  <div class="head" role="row" data-testid="list-head" title={keyOrder ? t.sortUnavailable(int(SORT_LIMIT)) : undefined}>
    {#each [['name', t.colName], ['kind', t.colKind], ['size', t.colSize]] as [key, label] (key)}
      <div class="h c-{key}" role="columnheader" aria-sort={ariaSort(key as SortKey)}>
        <button
          class="hbtn"
          disabled={!sortable}
          onclick={() => headerClick(key as SortKey)}
          aria-label={sortable ? t.sortBy(label, sort.key === key ? !sort.desc : false) : label}
          data-testid="sort-{key}"
        >
          <span>{label}</span>
          {#if sortable && sort.key === key}
            <svg class="arrow" class:desc={sort.desc} viewBox="0 0 10 10" aria-hidden="true"><path d="M2 6.5L5 3.5 8 6.5" /></svg>
          {/if}
        </button>
      </div>
    {/each}
  </div>

  {#if st.anchored}
    <div class="anchor-note" role="status" data-testid="anchored">
      <span>{t.anchoredNote}</span>
      <button class="btn quiet small" onclick={fromStart} data-testid="from-start">{t.fromStart}</button>
    </div>
  {/if}

  <div
    class="scroller"
    bind:this={scroller}
    bind:clientHeight={viewport}
    onscroll={() => (scrollTop = scroller?.scrollTop ?? 0)}
    {onkeydown}
    tabindex="0"
    role="listbox"
    aria-label={t.colName}
    aria-activedescendant={selected >= 0 ? `row-${selected}` : undefined}
    data-testid="file-list"
    data-mode={st.mode}
  >
    {#if st.done && st.count === 0 && !st.error}
      <div class="state">{t.emptyDir}</div>
    {:else if st.error && st.count === 0}
      <div class="state error" role="alert">
        <div>{t.errors[st.error.kind]}</div>
        <div class="faint detail">{st.error.message}</div>
        <button class="btn" onclick={() => listing.retry()}>{t.retry}</button>
      </div>
    {:else}
      <div class="spacer" style:height="{lay.height}px">
        <div class="window" style:transform="translateY({lay.offset}px)">
          {#each rows as r (r.index)}
            {#if r.entry}
              <!-- Keys are handled once by the listbox (aria-activedescendant), not per row. -->
              <!-- svelte-ignore a11y_click_events_have_key_events, a11y_interactive_supports_focus -->
              <div
                class="row"
                class:selected={r.index === selected}
                id="row-{r.index}"
                role="option"
                aria-selected={r.index === selected}
                data-testid="file-row"
                data-kind={r.entry.kind}
                onclick={() => move(r.index)}
                ondblclick={() => activate(r.entry)}
                oncontextmenu={(ev) => contextAt(ev, r.index)}
              >
                <span class="c-name"><Icon kind={r.entry.kind} /><span class="name">{r.entry.name}</span></span>
                <span class="c-kind muted">{kindLabel(r.entry)}</span>
                <span class="c-size num muted">{r.entry.len === null ? '—' : size(r.entry.len)}</span>
              </div>
            {:else if st.error}
              <div class="row status error" data-testid="error-row">
                <span>{t.errors[st.error.kind]}</span>
                <button class="btn quiet" onclick={() => listing.retry()}>{t.retry}</button>
              </div>
            {:else}
              <div class="row status faint" data-testid="loading-row">{t.loading}</div>
            {/if}
          {/each}
        </div>
      </div>
    {/if}
  </div>

  <div class="foot faint num">
    {#if miss}
      <span class="miss" role="status" data-testid="typeahead-miss">{t.typeAheadMiss(miss)}</span>
    {/if}
    {#if keyOrder}
      <span class="order" title={t.sortUnavailable(int(SORT_LIMIT))} data-testid="key-order">{t.keyOrderNotice}</span>
    {/if}
    <span data-testid="list-count">{countText}</span>
  </div>
</div>

<style>
  .list {
    display: flex;
    flex-direction: column;
    min-height: 0;
    height: 100%;
    background: var(--surface);
  }
  .head,
  .row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 120px 96px;
    align-items: center;
    column-gap: 12px;
    padding: 0 14px;
  }
  .head {
    height: 28px;
    flex: none;
    border-bottom: 1px solid var(--border);
    color: var(--text-2);
    font-size: 12px;
    padding: 0 8px;
    column-gap: 0;
    grid-template-columns: minmax(0, 1fr) 132px 108px;
  }
  .h {
    min-width: 0;
    height: 100%;
    display: flex;
    align-items: center;
  }
  .h.c-size {
    justify-content: flex-end;
  }
  .hbtn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 22px;
    padding: 0 6px;
    border: 0;
    border-radius: 4px;
    background: none;
    color: inherit;
    font-size: 12px;
    max-width: 100%;
  }
  .hbtn:hover:not(:disabled) {
    background: var(--hover);
    color: var(--text);
  }
  .hbtn:disabled {
    color: inherit;
  }
  [aria-sort='ascending'] .hbtn,
  [aria-sort='descending'] .hbtn {
    color: var(--text);
    font-weight: 600;
  }
  .arrow {
    width: 10px;
    height: 10px;
    flex: none;
  }
  .arrow.desc {
    transform: rotate(180deg);
  }
  .arrow path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .c-size {
    text-align: right;
  }
  .anchor-note {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 3px 14px;
    font-size: 12px;
    color: var(--warn-text);
    background: var(--warn-bg);
    border-bottom: 1px solid var(--border);
  }
  .scroller {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    overflow-x: hidden;
    position: relative;
  }
  .scroller:focus-visible {
    outline-offset: -2px;
  }
  .spacer {
    position: relative;
  }
  .window {
    position: absolute;
    top: 0;
    left: 0;
    right: 0;
    will-change: transform;
  }
  .row {
    height: 28px;
    white-space: nowrap;
  }
  .row:nth-child(even) {
    background: color-mix(in srgb, var(--surface-2) 45%, transparent);
  }
  .row:hover {
    background: var(--hover);
  }
  .row.selected {
    background: var(--selection);
  }
  .scroller:focus .row.selected {
    background: var(--selection-strong);
    color: var(--accent-text);
  }
  .scroller:focus .row.selected .muted {
    color: inherit;
    opacity: 0.85;
  }
  .row.status {
    display: flex;
    gap: 12px;
  }
  .row.error,
  .state.error {
    color: var(--danger);
  }
  .c-name {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .name,
  .c-kind {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .state {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    height: 100%;
    color: var(--text-2);
    padding: 24px;
    text-align: center;
  }
  .detail {
    font-size: 12px;
    max-width: 480px;
    overflow-wrap: anywhere;
  }
  .foot {
    flex: none;
    height: 24px;
    padding: 0 14px;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 12px;
    border-top: 1px solid var(--border);
    font-size: 12px;
    background: var(--bg);
    white-space: nowrap;
  }
  .miss {
    margin-right: auto;
    color: var(--text-2);
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .order {
    padding: 0 6px;
    border: 1px solid var(--border-strong);
    border-radius: 8px;
    cursor: help;
  }
</style>
