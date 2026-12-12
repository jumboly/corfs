<script lang="ts" module>
  export type JumpResult = 'ok' | 'not_found' | 'invalid' | 'error';
</script>

<script lang="ts">
  import { tick } from 'svelte';
  import { collapse, segments } from '../lib/breadcrumb';
  import { t } from '../lib/strings';
  import Menu from './Menu.svelte';

  let {
    rootName,
    dir,
    editValue,
    canBack,
    canForward,
    onback,
    onforward,
    onup,
    onnavigate,
    onjump,
  }: {
    /** Label of the root segment (the archive's file name). */
    rootName: string;
    /** The directory shown, as stored. */
    dir: string;
    /** What the text field starts with (the selection's path, or `dir`). */
    editValue: string;
    canBack: boolean;
    canForward: boolean;
    onback: () => void;
    onforward: () => void;
    onup: () => void;
    onnavigate: (path: string) => void;
    onjump: (typed: string) => Promise<JumpResult>;
  } = $props();

  let editing = $state(false);
  let text = $state('');
  let status = $state<JumpResult>('ok');
  let input: HTMLInputElement | undefined = $state();
  let crumbs: HTMLDivElement | undefined = $state();
  let measure: HTMLDivElement | undefined = $state();
  let avail = $state(0);
  let widths = $state<number[]>([]);
  let moreWidth = $state(28);
  let menu = $state<{ x: number; y: number } | null>(null);

  const segs = $derived(segments(dir));
  const layout = $derived(
    widths.length === segs.length ? collapse(widths, avail, moreWidth) : { shown: segs.map((_, i) => i), hidden: [] },
  );

  // Widths come from an invisible copy of all segments, re-measured when the path changes.
  $effect(() => {
    void segs;
    void rootName;
    tick().then(() => {
      if (!measure) return;
      const els = [...measure.querySelectorAll<HTMLElement>('[data-seg]')];
      widths = els.map((e) => e.getBoundingClientRect().width);
      const m = measure.querySelector<HTMLElement>('[data-more]');
      if (m) moreWidth = m.getBoundingClientRect().width;
    });
  });

  /** Switches to the text field (click on empty space, or ⌘L). */
  export async function edit() {
    editing = true;
    text = editValue;
    status = 'ok';
    await tick();
    input?.focus();
    input?.select();
  }

  function cancel() {
    editing = false;
    status = 'ok';
  }

  async function submit(ev: SubmitEvent) {
    ev.preventDefault();
    status = await onjump(text);
    if (status === 'ok') editing = false;
  }

  function onkeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      cancel();
    }
  }

  function crumbClick(ev: MouseEvent) {
    // Only the empty space around the segments switches to editing.
    if (ev.target === ev.currentTarget) edit();
  }

  function openMore(ev: MouseEvent) {
    const r = (ev.currentTarget as HTMLElement).getBoundingClientRect();
    menu = { x: r.left, y: r.bottom + 4 };
  }

  const label = (i: number) => (i === 0 ? rootName || t.root : segs[i].name);
</script>

<div class="bar" data-testid="path-bar">
  <div class="nav">
    <button class="btn quiet icon" title={t.back} aria-label={t.back} disabled={!canBack} onclick={onback} data-testid="back">
      <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M10 3.5L5.5 8l4.5 4.5" /></svg>
    </button>
    <button
      class="btn quiet icon"
      title={t.forward}
      aria-label={t.forward}
      disabled={!canForward}
      onclick={onforward}
      data-testid="forward"
    >
      <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M6 3.5L10.5 8 6 12.5" /></svg>
    </button>
    <button class="btn quiet icon" title={t.up} aria-label={t.up} disabled={dir === ''} onclick={onup} data-testid="up">
      <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 13V3.5M3.5 8L8 3.5 12.5 8" /></svg>
    </button>
  </div>

  {#if editing}
    <form class="field" class:bad={status !== 'ok'} onsubmit={submit}>
      <span class="sr">{t.pathLabel}</span>
      <span class="slash" aria-hidden="true">/</span>
      <input
        bind:this={input}
        bind:value={text}
        oninput={() => (status = 'ok')}
        onblur={() => {
          if (status === 'ok') cancel();
        }}
        {onkeydown}
        spellcheck="false"
        autocomplete="off"
        placeholder={t.pathPlaceholder}
        aria-label={t.pathLabel}
        aria-invalid={status !== 'ok'}
        data-testid="path-input"
      />
      {#if status === 'not_found' || status === 'invalid'}
        <span class="msg" role="status" data-testid="path-status">
          {status === 'not_found' ? t.pathNotFound : t.pathInvalid}
        </span>
      {/if}
    </form>
  {:else}
    <!-- Clicking the empty part of the bar edits the path; ⌘L does the same from the keyboard. -->
    <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
    <div
      class="field crumbs"
      bind:this={crumbs}
      bind:clientWidth={avail}
      onclick={crumbClick}
      title={t.pathEditHint}
      data-testid="breadcrumbs"
    >
      <nav aria-label={t.pathLabel}>
        <ol>
          {#each layout.shown as i, k (segs[i].path)}
            {#if k === 1 && layout.hidden.length > 0}
              <li class="seg">
                <span class="sep" aria-hidden="true">›</span>
                <button class="crumb more" aria-label={t.pathMore} aria-haspopup="menu" onclick={openMore} data-testid="crumb-more">
                  …
                </button>
              </li>
            {/if}
            <li class="seg">
              {#if i > 0}<span class="sep" aria-hidden="true">›</span>{/if}
              <button
                class="crumb"
                class:root={i === 0}
                aria-current={i === segs.length - 1 ? 'location' : undefined}
                onclick={() => onnavigate(segs[i].path)}
                data-testid="crumb"
                data-path={segs[i].path}
              >
                {label(i)}
              </button>
            </li>
          {/each}
        </ol>
      </nav>
    </div>
  {/if}

  <!-- Off-screen copy used only to measure segment widths. -->
  <div class="measure" aria-hidden="true" bind:this={measure}>
    {#each segs as s, i (s.path)}
      <span class="seg" data-seg>{#if i > 0}<span class="sep">›</span>{/if}<span class="crumb" class:root={i === 0}>{label(i)}</span></span>
    {/each}
    <span class="seg" data-more><span class="sep">›</span><span class="crumb more">…</span></span>
  </div>
</div>

{#if menu}
  <Menu
    x={menu.x}
    y={menu.y}
    label={t.pathMore}
    items={layout.hidden.map((i) => ({ label: segs[i].name, testid: 'crumb-hidden', action: () => onnavigate(segs[i].path) }))}
    onclose={(restore) => {
      menu = null;
      if (restore) crumbs?.querySelector<HTMLElement>('[data-testid="crumb-more"]')?.focus();
    }}
  />
{/if}

<style>
  .bar {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 1;
    min-width: 0;
    position: relative;
  }
  .nav {
    display: flex;
    gap: 2px;
    flex: none;
  }
  .icon {
    width: 28px;
    padding: 0;
    justify-content: center;
  }
  .icon svg {
    width: 14px;
    height: 14px;
  }
  .icon path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.6;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .field {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    height: 28px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    padding: 0 8px;
    gap: 2px;
  }
  .field:focus-within {
    border-color: var(--focus);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--focus) 22%, transparent);
  }
  .crumbs:focus-within {
    border-color: var(--border-strong);
    box-shadow: none;
  }
  .crumbs {
    padding: 0 4px;
    cursor: text;
    overflow: hidden;
  }
  .field.bad {
    border-color: var(--danger);
  }
  .field.bad:focus-within {
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--danger) 20%, transparent);
  }
  nav {
    min-width: 0;
    pointer-events: none;
  }
  ol {
    display: flex;
    align-items: center;
    list-style: none;
    margin: 0;
    padding: 0;
    min-width: 0;
  }
  .seg {
    display: flex;
    align-items: center;
    flex: none;
    white-space: nowrap;
  }
  .seg:last-child {
    flex: 0 1 auto;
    min-width: 0;
  }
  .sep {
    color: var(--text-3);
    padding: 0 3px;
    font-size: 12px;
  }
  .crumb {
    pointer-events: auto;
    max-width: 240px;
    height: 22px;
    padding: 0 6px;
    border: 0;
    border-radius: 4px;
    background: none;
    font-size: 12px;
    color: var(--text-2);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .seg:last-child .crumb {
    max-width: 100%;
    color: var(--text);
    font-weight: 500;
  }
  .crumb:hover {
    background: var(--hover);
    color: var(--text);
  }
  .crumb.more {
    letter-spacing: 1px;
  }
  .measure {
    position: absolute;
    visibility: hidden;
    pointer-events: none;
    left: 0;
    top: 0;
    display: flex;
    white-space: nowrap;
  }
  .measure .crumb {
    display: inline-block;
  }
  .slash {
    color: var(--text-3);
    font-family: var(--mono);
    font-size: 12px;
  }
  input {
    flex: 1;
    min-width: 0;
    border: 0;
    outline: 0;
    background: transparent;
    color: var(--text);
    font: 12px/1 var(--mono);
    user-select: text;
    -webkit-user-select: text;
  }
  input::placeholder {
    color: var(--text-3);
    font-family: var(--font);
  }
  .msg {
    flex: none;
    font-size: 12px;
    color: var(--danger);
    background: var(--danger-bg);
    padding: 1px 8px;
    border-radius: 10px;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
</style>
