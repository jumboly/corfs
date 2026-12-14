<script lang="ts">
  import type { ArchiveId } from '../lib/api';
  import { TreeNode } from '../lib/tree.svelte';
  import { t } from '../lib/strings';
  import { sameName } from '../lib/paths';
  import Icon from './Icon.svelte';

  let {
    root,
    id,
    current,
    caseInsensitive,
    onnavigate,
    oncontext,
  }: {
    root: TreeNode;
    id: ArchiveId;
    current: string;
    caseInsensitive: boolean;
    onnavigate: (path: string) => void;
    /** Context menu for folder `path` at a viewport position; `back` refocuses the node. */
    oncontext?: (path: string, x: number, y: number, back: () => void) => void;
  } = $props();

  function context(ev: MouseEvent, n: TreeNode) {
    ev.preventDefault();
    const b = ev.currentTarget as HTMLElement;
    oncontext?.(n.path, ev.clientX, ev.clientY, () => b.focus());
  }

  const isCurrent = (n: TreeNode) => sameName(n.path, current, caseInsensitive);

  function toggle(n: TreeNode) {
    if (n.expanded) n.expanded = false;
    else n.expand(id);
  }

  function onkeydown(ev: KeyboardEvent, n: TreeNode) {
    if (ev.key === 'ArrowRight' && !n.expanded) {
      ev.preventDefault();
      n.expand(id);
    } else if (ev.key === 'ArrowLeft' && n.expanded) {
      ev.preventDefault();
      n.expanded = false;
    } else if (ev.key === 'ContextMenu' || (ev.key === 'F10' && ev.shiftKey)) {
      ev.preventDefault();
      const b = ev.currentTarget as HTMLElement;
      const r = b.getBoundingClientRect();
      oncontext?.(n.path, r.left + 24, r.bottom, () => b.focus());
    }
  }
</script>

{#snippet node(n: TreeNode)}
  <li role="treeitem" aria-expanded={n.expanded} aria-selected={isCurrent(n)}>
    <div class="row" class:current={isCurrent(n)} style:padding-left="{6 + n.depth * 12}px">
      <button
        class="chev"
        class:open={n.expanded}
        tabindex="-1"
        aria-label={n.expanded ? t.collapse : t.expand}
        onclick={() => toggle(n)}
        disabled={n.children !== null && n.children.length === 0 && n.next === null}
      >
        <svg viewBox="0 0 10 10" aria-hidden="true"><path d="M3.5 2l3 3-3 3" /></svg>
      </button>
      <button
        class="label"
        data-testid="tree-node"
        data-path={n.path}
        onclick={() => {
          onnavigate(n.path);
          if (!n.expanded) n.expand(id);
        }}
        onkeydown={(e) => onkeydown(e, n)}
        oncontextmenu={(e) => context(e, n)}
      >
        <Icon kind="dir" />
        <span class="name">{n.depth === 0 ? n.name || t.root : n.name}</span>
      </button>
    </div>
    {#if n.expanded}
      <ul role="group">
        {#each n.children ?? [] as c (c.path)}
          {@render node(c)}
        {/each}
        {#if n.loading}
          <li class="note faint" style:padding-left="{28 + (n.depth + 1) * 12}px">{t.loading}</li>
        {:else if n.error}
          <li class="note error" style:padding-left="{28 + (n.depth + 1) * 12}px">
            {t.errors[n.error.kind]}
            <button class="btn quiet small" onclick={() => n.loadMore(id)}>{t.retry}</button>
          </li>
        {:else if n.next}
          <li class="note" style:padding-left="{22 + (n.depth + 1) * 12}px">
            <button class="btn quiet small" data-testid="tree-more" onclick={() => n.loadMore(id)}>
              {t.loadMore}（{n.children?.length ?? 0}+）
            </button>
          </li>
        {/if}
      </ul>
    {/if}
  </li>
{/snippet}

<ul class="tree" role="tree" aria-label={t.archive}>
  {@render node(root)}
</ul>

<style>
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .tree {
    padding: 6px 0;
    /* Deep paths scroll sideways instead of squeezing names to nothing. */
    min-width: 100%;
    width: max-content;
  }
  .row {
    display: flex;
    align-items: center;
    height: 26px;
    padding-right: 8px;
    border-radius: 5px;
    margin: 0 6px;
  }
  .row:hover {
    background: var(--hover);
  }
  .row.current {
    background: var(--selection);
  }
  .chev {
    flex: none;
    width: 16px;
    height: 16px;
    padding: 0;
    border: 0;
    background: none;
    display: grid;
    place-items: center;
    color: var(--text-3);
  }
  .chev:disabled {
    visibility: hidden;
  }
  .chev svg {
    width: 10px;
    height: 10px;
    transition: transform 0.12s ease;
  }
  .chev.open svg {
    transform: rotate(90deg);
  }
  .chev path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.4;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .label {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    height: 24px;
    padding: 0 4px;
    border: 0;
    background: none;
    text-align: left;
    border-radius: 4px;
  }
  .name {
    white-space: nowrap;
  }
  .note {
    height: 26px;
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 12px;
  }
  .note.error {
    color: var(--danger);
  }
</style>
