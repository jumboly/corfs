<script lang="ts">
  import { onMount } from 'svelte';
  import type { TaskId } from '../lib/api';
  import { int, size } from '../lib/format';
  import { t } from '../lib/strings';
  import {
    extractNote,
    formatElapsed,
    fraction,
    middleTruncate,
    packResult,
    resultNumber,
    type TaskView,
  } from '../lib/tasks';

  let {
    tasks,
    oncancel,
    ondismiss,
    onopenarchive,
  }: {
    tasks: TaskView[];
    oncancel: (id: TaskId) => void;
    ondismiss: (id: TaskId) => void;
    /** "Open" on a finished pack. */
    onopenarchive: (path: string) => void;
  } = $props();

  let openId = $state<TaskId | null>(null);
  let bar: HTMLDivElement | undefined = $state();
  const open = $derived(tasks.find((x) => x.id === openId) ?? null);

  function stateOf(x: TaskView): 'running' | 'ok' | 'cancelled' | 'failed' {
    return x.end ? x.end.outcome : 'running';
  }

  function summary(x: TaskView): string {
    const kind = t.taskKinds[x.kind];
    const end = x.end;
    if (!end) return t.taskRunning(kind);
    if (end.outcome === 'ok') {
      if (x.kind === 'pack') {
        const r = packResult(x);
        return t.taskPackOk(int(r?.files ?? 0), size(r?.archiveBytes ?? 0));
      }
      if (x.kind === 'verify') return t.taskVerifyOk(int(resultNumber(x, 'files')));
      return t.taskExtractOk(int(resultNumber(x, 'files')));
    }
    const head = end.outcome === 'cancelled' ? t.taskCancelled(kind) : t.taskFailed(kind);
    const cleanup = extractNote(x)?.cleanup;
    const tail = cleanup ? t.cleanup[cleanup] : '';
    const why = end.outcome === 'failed' && end.error ? `: ${end.error.message}` : '';
    return `${head}${why}${tail ? `　${tail}` : ''}`;
  }

  function filesText(x: TaskView): string {
    const p = x.progress;
    return t.taskFiles(int(p.files), p.totalFiles === null ? null : int(p.totalFiles));
  }

  // The details close on Esc and on a press outside the bar.
  onMount(() => {
    const outside = (ev: PointerEvent) => {
      if (openId !== null && bar && !bar.contains(ev.target as Node)) openId = null;
    };
    window.addEventListener('pointerdown', outside, true);
    return () => window.removeEventListener('pointerdown', outside, true);
  });

  // Finished and dismissed: its details go too.
  $effect(() => {
    if (openId !== null && !open) openId = null;
  });
</script>

<div class="taskbar" bind:this={bar} data-testid="taskbar">
  {#if open}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <section
      class="details"
      id="task-details"
      aria-label={t.taskDetailsTitle(t.taskKinds[open.kind])}
      data-testid="task-details"
      onkeydown={(e) => {
        if (e.key === 'Escape') {
          e.stopPropagation();
          openId = null;
        }
      }}
    >
      <header>
        <h3>{t.taskDetailsTitle(t.taskKinds[open.kind])}</h3>
        <button class="btn quiet small" onclick={() => (openId = null)}>{t.taskDismiss}</button>
      </header>
      <dl>
        <dt>{t.taskState}</dt>
        <dd data-testid="task-details-state">
          {({ running: t.taskStateRunning, ok: t.taskStateOk, cancelled: t.taskStateCancelled, failed: t.taskStateFailed })[
            stateOf(open)
          ]}
        </dd>
        <dt>{t.taskProgressFiles}</dt>
        <dd class="num">{filesText(open)}</dd>
        {#if open.kind !== 'verify' || open.progress.bytes > 0}
          <dt>{t.taskProgressBytes}</dt>
          <dd class="num">{size(open.progress.bytes)}</dd>
        {/if}
        <dt>{t.taskElapsed}</dt>
        <dd class="num">{t.elapsed(formatElapsed(open.elapsedMs))}</dd>
        {#if open.progress.path}
          <dt>{open.end ? t.taskLast : t.taskCurrent}</dt>
          <dd class="mono selectable wrap">{open.progress.path}</dd>
        {/if}
        {#if packResult(open)}
          {@const r = packResult(open)!}
          <dt>{t.taskOutput}</dt>
          <dd class="mono selectable wrap">{r.path}</dd>
          <dt>{t.stats.files}</dt>
          <dd class="num">{int(r.files)}</dd>
          <dt>{t.stats.dirs}</dt>
          <dd class="num">{int(r.dirs)}</dd>
          <dt>{t.stats.dataBytes}</dt>
          <dd class="num">{size(r.dataBytes)}</dd>
          <dt>{t.stats.dedupedFiles}</dt>
          <dd class="num">{int(r.dedupedFiles)}（{size(r.dedupedBytes)}）</dd>
          <dt>{t.stats.indexBytes}</dt>
          <dd class="num">{size(r.indexBytes)}</dd>
          <dt>{t.stats.archiveBytes}</dt>
          <dd class="num">{size(r.archiveBytes)}</dd>
        {/if}
        {#if extractNote(open)}
          {@const n = extractNote(open)!}
          <dt>{t.taskOutput}</dt>
          <dd class="mono selectable wrap" data-testid="task-details-out">{n.out}</dd>
        {/if}
      </dl>
      {#if open.end?.error && open.end.outcome === 'failed'}
        <div class="err" role="alert">
          <pre class="selectable" data-testid="task-details-error">{open.end.error.message}</pre>
          {#if open.kind === 'verify' && open.end.error.kind === 'corrupt'}
            <p data-testid="verify-help">{t.verifyCorruptHelp}</p>
          {/if}
        </div>
      {/if}
      {#if extractNote(open)?.cleanup && open.end?.outcome !== 'ok'}
        {@const n = extractNote(open)!}
        <p class="note" data-testid="task-details-cleanup">
          {t.cleanup[n.cleanup!]}{n.detail ? `（${n.detail}）` : ''}
        </p>
      {/if}
      {#if packResult(open)}
        <div class="actions">
          <button class="btn primary small" onclick={() => onopenarchive(packResult(open)!.path)}>{t.openIt}</button>
        </div>
      {/if}
    </section>
  {/if}

  {#each tasks as x (x.id)}
    {@const st = stateOf(x)}
    {@const f = fraction(x.progress)}
    <div class="task {st}" data-testid="task-{x.kind}" data-state={st}>
      <button
        class="summary"
        aria-expanded={openId === x.id}
        aria-controls="task-details"
        title={t.taskShowDetails}
        onclick={() => (openId = openId === x.id ? null : x.id)}
        data-testid="task-summary"
      >
        {#if st === 'running'}
          <span class="label">{t.taskRunning(t.taskKinds[x.kind])}</span>
          <span
            class="meter"
            class:indeterminate={f === null}
            role="progressbar"
            aria-label={t.taskKinds[x.kind]}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={f === null ? undefined : Math.round(f * 100)}
          >
            <span class="fill" style:width={f === null ? undefined : `${f * 100}%`}></span>
          </span>
          <span class="num count" data-testid="task-files">{filesText(x)}</span>
          {#if x.progress.bytes > 0}<span class="num faint">{size(x.progress.bytes)}</span>{/if}
          <span class="path mono faint" data-testid="task-path">{middleTruncate(x.progress.path, 72)}</span>
        {:else}
          <svg class="mark" viewBox="0 0 16 16" aria-hidden="true">
            {#if st === 'ok'}<path d="M3.5 8.5l3 3 6-7" />{:else if st === 'cancelled'}<path d="M4 8h8" />{:else}<path
                d="M8 3.5v5.5M8 11.5v1"
              />{/if}
          </svg>
          <span class="result" data-testid="task-result">{summary(x)}</span>
        {/if}
      </button>
      {#if st === 'running'}
        <button class="btn quiet small" onclick={() => oncancel(x.id)} data-testid="task-cancel">{t.taskCancel}</button>
      {:else}
        <button class="btn quiet small" onclick={() => ondismiss(x.id)} data-testid="task-dismiss">{t.taskDismiss}</button>
      {/if}
    </div>
  {/each}
</div>

<style>
  .taskbar {
    flex: none;
    position: relative;
    border-top: 1px solid var(--border);
    background: var(--bg);
    font-size: 12px;
  }
  .task {
    display: flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    padding: 0 8px 0 4px;
  }
  .task + .task {
    border-top: 1px solid var(--border);
  }
  .summary {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 10px;
    height: 24px;
    padding: 0 8px;
    border: 0;
    border-radius: 5px;
    background: none;
    text-align: left;
    white-space: nowrap;
  }
  .summary:hover {
    background: var(--hover);
  }
  .label {
    flex: none;
    font-weight: 500;
  }
  .meter {
    flex: none;
    position: relative;
    width: 160px;
    height: 6px;
    border-radius: 3px;
    background: var(--surface-2);
    box-shadow: inset 0 0 0 1px var(--border);
    overflow: hidden;
  }
  .fill {
    position: absolute;
    inset: 0 auto 0 0;
    border-radius: 3px;
    background: var(--accent);
    transition: width 0.1s linear;
  }
  .indeterminate .fill {
    width: 30%;
    animation: slide 1.2s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      left: -30%;
    }
    to {
      left: 100%;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .indeterminate .fill {
      animation: none;
      width: 100%;
      opacity: 0.4;
    }
  }
  .count {
    flex: none;
  }
  .path {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .mark {
    flex: none;
    width: 14px;
    height: 14px;
  }
  .mark path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .result {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .ok .mark {
    color: var(--accent);
  }
  .cancelled {
    color: var(--text-2);
  }
  .failed .summary {
    color: var(--danger);
  }
  .details {
    position: absolute;
    left: 8px;
    bottom: calc(100% + 6px);
    z-index: 40;
    width: min(560px, calc(100vw - 16px));
    max-height: min(420px, calc(100vh - 120px));
    overflow: auto;
    padding: 10px 14px 12px;
    border: 1px solid var(--border-strong);
    border-radius: 8px;
    background: var(--surface);
    box-shadow:
      0 8px 24px rgb(0 0 0 / 0.16),
      0 1px 3px rgb(0 0 0 / 0.1);
  }
  .details header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 6px;
  }
  h3 {
    margin: 0;
    font-size: 13px;
    font-weight: 600;
  }
  dl {
    margin: 0;
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    column-gap: 14px;
    row-gap: 3px;
  }
  dt {
    color: var(--text-3);
  }
  dd {
    margin: 0;
  }
  .wrap {
    overflow-wrap: anywhere;
  }
  .err {
    margin-top: 10px;
    padding: 8px 10px;
    border-radius: var(--radius);
    background: var(--danger-bg);
    color: var(--danger);
  }
  .err-kind {
    font-weight: 500;
  }
  pre {
    margin: 4px 0 0;
    font-family: var(--mono);
    font-size: 12px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .err p,
  .note {
    margin: 6px 0 0;
  }
  .note {
    color: var(--warn-text);
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    margin-top: 8px;
  }
</style>
