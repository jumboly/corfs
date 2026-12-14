<script lang="ts">
  import { onMount } from 'svelte';
  import type { ArchiveId, FileInfo } from '../lib/api';
  import { basename } from '../lib/paths';
  import { size } from '../lib/format';
  import { t } from '../lib/strings';
  import Preview from './Preview.svelte';

  let {
    id,
    info,
    onclose,
    onstep,
  }: {
    id: ArchiveId;
    info: FileInfo;
    onclose: () => void;
    /** Previous (-1) or next (+1) file in the list's order. */
    onstep: (delta: 1 | -1) => void;
  } = $props();

  let el: HTMLDivElement | undefined = $state();
  let dims = $state<string | null>(null);

  onMount(() => el?.focus());

  function keydown(ev: KeyboardEvent) {
    if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
    const k = ev.key;
    if (k === 'Escape' || k === ' ') {
      ev.preventDefault();
      onclose();
    } else if (k === 'ArrowRight' || k === 'ArrowDown') {
      ev.preventDefault();
      onstep(1);
    } else if (k === 'ArrowLeft' || k === 'ArrowUp') {
      ev.preventDefault();
      onstep(-1);
    } else if (k === 'Tab') {
      // The overlay is modal: focus stays on it.
      ev.preventDefault();
    }
    ev.stopPropagation();
  }
</script>

<div
  class="ql"
  role="dialog"
  aria-modal="true"
  aria-label={`${t.quickLook}: ${basename(info.path)}`}
  tabindex="-1"
  bind:this={el}
  onkeydown={keydown}
  data-testid="quicklook"
>
  <header>
    <span class="name">{basename(info.path)}</span>
    <span class="meta faint num">{size(info.len ?? 0)}{dims ? ` · ${dims}` : ''}</span>
    <button class="btn quiet small" onclick={onclose} title={t.quickLookClose} data-testid="quicklook-close">
      {t.quickLookClose}
    </button>
  </header>
  <div class="body">
    <Preview {id} {info} large ondims={(d) => (dims = d)} />
  </div>
</div>

<style>
  .ql {
    position: fixed;
    inset: 0;
    z-index: 40;
    display: flex;
    flex-direction: column;
    background: var(--surface);
  }
  .ql:focus {
    outline: none;
  }
  header {
    flex: none;
    display: flex;
    align-items: center;
    gap: 12px;
    height: 40px;
    padding: 0 12px 0 16px;
    border-bottom: 1px solid var(--border);
    background: var(--bg);
  }
  .name {
    font-weight: 600;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .meta {
    font-size: 12px;
    white-space: nowrap;
  }
  .btn {
    margin-left: auto;
  }
  .body {
    flex: 1;
    min-height: 0;
  }
</style>
