<script lang="ts">
  import { api, type ArchiveId, type Entry } from '../lib/api';
  import { PagedList, layout, revealScrollTop } from '../lib/paging';
  import { sameName } from '../lib/paths';
  import { int, size } from '../lib/format';
  import { t } from '../lib/strings';
  import Icon from './Icon.svelte';

  let {
    id,
    dir,
    caseInsensitive,
    selectName = null,
    onselect,
    onopendir,
    onup,
  }: {
    id: ArchiveId;
    dir: string;
    caseInsensitive: boolean;
    /** Select this entry once it shows up in the first loaded rows (path-bar jumps). */
    selectName?: string | null;
    onselect: (entry: Entry | null) => void;
    onopendir: (entry: Entry) => void;
    onup: () => void;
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
  let pending: string | null = null;

  // Read the props here, not only inside the fetch callback: that is what makes a new
  // directory produce a new list.
  const list = $derived.by(() => {
    const archive = id;
    const path = dir;
    return new PagedList((after, limit) => api.listDir(archive, path, after, limit, false), {
      pageSize: PAGE,
      keepPages: KEEP,
      onChange: () => version++,
    });
  });

  // A new directory: fresh scroll position and selection; the old list stops updating.
  $effect(() => {
    const l = list;
    selected = -1;
    scrollTop = 0;
    if (scroller) scroller.scrollTop = 0;
    pending = selectName;
    return () => l.dispose();
  });

  const lay = $derived.by(() => {
    void version;
    return layout(list.displayCount, ROW, viewport, scrollTop);
  });
  const visible = $derived(Math.ceil(viewport / ROW) + 2);
  const rows = $derived.by(() => {
    void version;
    const out: { index: number; entry: Entry | undefined }[] = [];
    const end = Math.min(list.displayCount, lay.first + visible);
    for (let i = lay.first; i < end; i++) out.push({ index: i, entry: list.get(i) });
    return out;
  });

  $effect(() => {
    void version;
    list.ensure(lay.first, lay.first + visible);
  });

  // Path-bar jump to a file (or "up" from a directory): select that entry if it is
  // among the rows loaded so far; in a huge directory it may not be, which is fine.
  $effect(() => {
    void version;
    if (pending === null || (list.count === 0 && !list.done && !list.error)) return;
    const want = pending;
    pending = null;
    for (let i = 0; i < list.count; i++) {
      const e = list.get(i);
      if (e && sameName(e.name, want, caseInsensitive)) {
        move(i);
        return;
      }
    }
  });

  const countText = $derived.by(() => {
    void version;
    return list.done ? t.count(int(list.count)) : list.count > 0 ? t.countAtLeast(int(list.count)) : '';
  });

  function move(i: number) {
    if (list.count === 0) return;
    i = Math.max(0, Math.min(i, list.count - 1));
    selected = i;
    onselect(list.get(i) ?? null);
    const st = revealScrollTop(i, list.displayCount, ROW, viewport, scrollTop);
    if (st !== null && scroller) {
      scroller.scrollTop = st;
      scrollTop = scroller.scrollTop;
    }
  }

  function activate(e: Entry | undefined) {
    if (e?.kind === 'dir') onopendir(e);
  }

  function onkeydown(ev: KeyboardEvent) {
    const page = Math.max(1, Math.floor(viewport / ROW) - 1);
    const keys: Record<string, () => void> = {
      ArrowDown: () => move(selected + 1),
      ArrowUp: () => move(selected < 0 ? 0 : selected - 1),
      PageDown: () => move(selected + page),
      PageUp: () => move(selected - page),
      Home: () => move(0),
      End: () => move(list.count - 1),
      Enter: () => activate(list.get(selected)),
      Backspace: () => onup(),
    };
    const k = keys[ev.key];
    if (k && !ev.metaKey && !ev.ctrlKey && !ev.altKey) {
      ev.preventDefault();
      k();
    } else if (ev.key === 'ArrowUp' && ev.metaKey) {
      // Finder's "enclosing folder".
      ev.preventDefault();
      onup();
    }
  }
</script>

<div class="list">
  <div class="head" role="presentation">
    <span class="c-name">{t.colName}</span>
    <span class="c-kind">{t.colKind}</span>
    <span class="c-size">{t.colSize}</span>
  </div>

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
  >
    {#if list.done && list.count === 0}
      <div class="state">{t.emptyDir}</div>
    {:else if list.error && list.count === 0}
      <div class="state error" role="alert">
        <div>{t.errors[list.error.kind]}</div>
        <div class="faint detail">{list.error.message}</div>
        <button class="btn" onclick={() => list.retry()}>{t.retry}</button>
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
              >
                <span class="c-name"><Icon kind={r.entry.kind} /><span class="name">{r.entry.name}</span></span>
                <span class="c-kind muted">{r.entry.kind === 'dir' ? t.kindDir : t.kindFile}</span>
                <span class="c-size num muted">{r.entry.len === null ? '—' : size(r.entry.len)}</span>
              </div>
            {:else if list.error}
              <div class="row status error" data-testid="error-row">
                <span>{t.errors[list.error.kind]}</span>
                <button class="btn quiet" onclick={() => list.retry()}>{t.retry}</button>
              </div>
            {:else}
              <div class="row status faint" data-testid="loading-row">{t.loading}</div>
            {/if}
          {/each}
        </div>
      </div>
    {/if}
  </div>

  <div class="foot faint num" data-testid="list-count">{countText}</div>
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
    grid-template-columns: minmax(0, 1fr) 96px 104px;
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
  }
  .c-size {
    text-align: right;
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
  .name {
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
    border-top: 1px solid var(--border);
    font-size: 12px;
    background: var(--bg);
  }
</style>
