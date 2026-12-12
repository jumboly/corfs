<script lang="ts">
  import type { SearchHit } from '../lib/api';
  import { int, size } from '../lib/format';
  import { layout, revealScrollTop } from '../lib/paging';
  import { basename, parent } from '../lib/paths';
  import type { SearchSession } from '../lib/search';
  import { t } from '../lib/strings';
  import Icon from './Icon.svelte';

  let {
    session,
    version,
    here,
    onselect,
    onnavigate,
    onscope,
    onclose,
  }: {
    session: SearchSession;
    /** Bumped on every change of `session` (a plain object). */
    version: number;
    /** The folder the search started from: the "this folder" scope. */
    here: string;
    onselect: (hit: SearchHit | null) => void;
    /** Enter / double-click: show the hit in its folder. */
    onnavigate: (hit: SearchHit) => void;
    onscope: (scope: string) => void;
    onclose: () => void;
  } = $props();

  const ROW = 28;
  let scroller: HTMLDivElement | undefined = $state();
  let scrollTop = $state(0);
  let viewport = $state(400);
  let selected = $state(-1);

  const s = $derived.by(() => {
    void version;
    const x = session;
    return {
      hits: x.hits,
      count: x.hits.length,
      running: x.running,
      more: x.more,
      stopped: x.stopped,
      error: x.error,
      pattern: x.pattern,
      scope: x.scope,
    };
  });

  // A new search: back to the top, nothing selected.
  let shown = '';
  $effect(() => {
    const key = `${s.pattern}\0${s.scope}`;
    if (key !== shown) {
      shown = key;
      selected = -1;
      scrollTop = 0;
      if (scroller) scroller.scrollTop = 0;
    }
  });

  const lay = $derived(layout(s.count, ROW, viewport, scrollTop));
  const rows = $derived.by(() => {
    const out: { index: number; hit: SearchHit }[] = [];
    const end = Math.min(s.count, lay.first + Math.ceil(viewport / ROW) + 2);
    for (let i = lay.first; i < end; i++) out.push({ index: i, hit: s.hits[i] });
    return out;
  });

  export function focus(selectFirst = false) {
    scroller?.focus();
    if (selectFirst && selected < 0 && s.count > 0) move(0);
  }

  function move(i: number) {
    if (s.count === 0) return;
    i = Math.max(0, Math.min(i, s.count - 1));
    selected = i;
    onselect(s.hits[i] ?? null);
    const st = revealScrollTop(i, s.count, ROW, viewport, scrollTop);
    if (st !== null && scroller) {
      scroller.scrollTop = st;
      scrollTop = scroller.scrollTop;
    }
  }

  function onkeydown(ev: KeyboardEvent) {
    const page = Math.max(1, Math.floor(viewport / ROW) - 1);
    const keys: Record<string, () => void> = {
      ArrowDown: () => move(selected + 1),
      ArrowUp: () => move(selected < 0 ? 0 : selected - 1),
      PageDown: () => move(selected + page),
      PageUp: () => move(selected - page),
      Home: () => move(0),
      End: () => move(s.count - 1),
      Enter: () => {
        const h = s.hits[selected];
        if (h) onnavigate(h);
      },
      Escape: () => onclose(),
    };
    const k = keys[ev.key];
    if (k && !ev.metaKey && !ev.ctrlKey && !ev.altKey) {
      ev.preventDefault();
      ev.stopPropagation();
      k();
    }
  }

  const folderOf = (p: string) => parent(p) || t.rootFolder;
  const wholeArchive = $derived(s.scope === '');
</script>

<div class="results" data-testid="search-results">
  <div class="bar" role="toolbar" aria-label={t.searchScope}>
    <span class="what">
      <span class="q" data-testid="search-pattern">「{s.pattern}」</span>
      {#if here !== ''}
        <span class="seg" role="radiogroup" aria-label={t.searchScope}>
          <button
            role="radio"
            aria-checked={!wholeArchive}
            class:on={!wholeArchive}
            onclick={() => onscope(here)}
            data-testid="scope-here"
            title={t.searchScopeDir(here)}>{t.searchHere}</button
          >
          <button
            role="radio"
            aria-checked={wholeArchive}
            class:on={wholeArchive}
            onclick={() => onscope('')}
            data-testid="scope-all">{t.searchScopeAll}</button
          >
        </span>
      {:else}
        <span class="faint">{t.searchScopeAll}</span>
      {/if}
    </span>
    <span class="count num" role="status" data-testid="search-count">
      {#if s.running}<span class="spinner" aria-hidden="true"></span>{/if}
      {s.running ? t.searchRunning(int(s.count)) : t.searchDone(int(s.count))}
    </span>
    {#if s.running}
      <button class="btn quiet small" onclick={() => session.stop()} data-testid="search-stop">{t.searchStop}</button>
    {/if}
    <button class="btn quiet small close" onclick={onclose} aria-label={t.searchClose} title={t.searchClose} data-testid="search-close">
      <svg viewBox="0 0 10 10" aria-hidden="true"><path d="M2 2l6 6M8 2l-6 6" /></svg>
    </button>
  </div>
  <div class="head" role="row">
    <span role="columnheader">{t.colName}</span>
    <span role="columnheader">{t.colFolder}</span>
    <span role="columnheader" class="c-size">{t.colSize}</span>
  </div>
  {#if s.more}
    <div class="notice" role="status" data-testid="search-more">{t.searchMore(int(s.count))}</div>
  {/if}
  <div
    class="scroller"
    bind:this={scroller}
    bind:clientHeight={viewport}
    onscroll={() => (scrollTop = scroller?.scrollTop ?? 0)}
    {onkeydown}
    tabindex="0"
    role="listbox"
    aria-label={t.searchPlaceholder}
    aria-activedescendant={selected >= 0 ? `hit-${selected}` : undefined}
    data-testid="search-list"
  >
    {#if s.error}
      <div class="state error" role="alert">
        <div>{t.errors[s.error.kind]}</div>
        <div class="faint detail selectable">{s.error.message}</div>
      </div>
    {:else if s.count === 0 && !s.running}
      <div class="state" data-testid="search-none">{s.stopped ? t.searchStopped : t.searchNone}</div>
    {:else}
      <div class="spacer" style:height="{lay.height}px">
        <div class="window" style:transform="translateY({lay.offset}px)">
          {#each rows as r (r.index)}
            <!-- Keys are handled by the listbox (aria-activedescendant), not per row. -->
            <!-- svelte-ignore a11y_click_events_have_key_events, a11y_interactive_supports_focus -->
            <div
              class="row"
              class:selected={r.index === selected}
              id="hit-{r.index}"
              role="option"
              aria-selected={r.index === selected}
              data-testid="search-row"
              data-path={r.hit.path}
              onclick={() => move(r.index)}
              ondblclick={() => onnavigate(r.hit)}
            >
              <span class="c-name"><Icon kind={r.hit.kind} /><span class="name">{basename(r.hit.path)}</span></span>
              <span class="c-folder muted" title={parent(r.hit.path)}>{folderOf(r.hit.path)}</span>
              <span class="c-size num muted">{r.hit.len === null ? '—' : size(r.hit.len)}</span>
            </div>
          {/each}
        </div>
      </div>
    {/if}
  </div>
  {#if s.stopped && s.count > 0}
    <div class="foot faint">{t.searchStopped}</div>
  {/if}
</div>

<style>
  .results {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-height: 0;
    background: var(--surface);
  }
  .bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    height: 34px;
    padding: 0 8px 0 14px;
    border-bottom: 1px solid var(--border);
    background: var(--bg);
    font-size: 12px;
  }
  .what {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 10px;
    white-space: nowrap;
  }
  .q {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .seg {
    display: inline-flex;
    flex: none;
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    overflow: hidden;
  }
  .seg button {
    height: 22px;
    padding: 0 9px;
    border: 0;
    background: var(--surface);
    font-size: 12px;
    color: var(--text-2);
  }
  .seg button + button {
    border-left: 1px solid var(--border-strong);
  }
  .seg button.on {
    background: var(--selection);
    color: var(--text);
    font-weight: 500;
  }
  .count {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--text-2);
  }
  .spinner {
    width: 11px;
    height: 11px;
    border-radius: 50%;
    border: 2px solid var(--border-strong);
    border-top-color: var(--accent);
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .spinner {
      animation-duration: 3s;
    }
  }
  .close {
    width: 26px;
    padding: 0;
    justify-content: center;
  }
  .close svg {
    width: 10px;
    height: 10px;
  }
  .close path {
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
  }
  .head,
  .row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) 96px;
    align-items: center;
    column-gap: 12px;
    padding: 0 14px;
  }
  .head {
    flex: none;
    height: 28px;
    border-bottom: 1px solid var(--border);
    color: var(--text-2);
    font-size: 12px;
  }
  .c-size {
    text-align: right;
  }
  .notice {
    flex: none;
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
  .c-name {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .name,
  .c-folder {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .state {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 100%;
    padding: 24px;
    color: var(--text-2);
    text-align: center;
  }
  .state.error {
    color: var(--danger);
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
