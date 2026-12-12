<script lang="ts" module>
  export type MenuItem =
    | {
        label: string;
        shortcut?: string;
        disabled?: boolean;
        /** Why the item is disabled, shown next to it (and as its tooltip). */
        hint?: string;
        testid?: string;
        action: () => void;
      }
    | 'separator';
</script>

<script lang="ts">
  import { onMount, tick } from 'svelte';

  let {
    items,
    x,
    y,
    label,
    onclose,
  }: {
    items: MenuItem[];
    /** Viewport position of the top-left corner (moved inside the window if needed). */
    x: number;
    y: number;
    label: string;
    /** `restoreFocus` is false when the menu closed because the user clicked elsewhere. */
    onclose: (restoreFocus: boolean) => void;
  } = $props();

  let el: HTMLDivElement | undefined = $state();
  let left = $state(0);
  let top = $state(0);

  const buttons = () => [...(el?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? [])];

  onMount(() => {
    left = x;
    top = y;
    tick().then(() => {
      if (!el) return;
      const r = el.getBoundingClientRect();
      left = Math.max(4, Math.min(x, window.innerWidth - r.width - 4));
      top = Math.max(4, Math.min(y, window.innerHeight - r.height - 4));
      buttons()[0]?.focus();
    });
    // Any press outside closes the menu (in the capture phase, before the target acts),
    // and so does leaving the window.
    const outside = (ev: PointerEvent) => {
      if (el && !el.contains(ev.target as Node)) onclose(false);
    };
    const blur = () => onclose(false);
    window.addEventListener('pointerdown', outside, true);
    window.addEventListener('blur', blur);
    return () => {
      window.removeEventListener('pointerdown', outside, true);
      window.removeEventListener('blur', blur);
    };
  });

  function keydown(ev: KeyboardEvent) {
    const bs = buttons();
    const i = bs.indexOf(document.activeElement as HTMLButtonElement);
    if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
      ev.preventDefault();
      const d = ev.key === 'ArrowDown' ? 1 : -1;
      bs[(i + d + bs.length) % bs.length]?.focus();
    } else if (ev.key === 'Home' || ev.key === 'End') {
      ev.preventDefault();
      bs[ev.key === 'Home' ? 0 : bs.length - 1]?.focus();
    } else if (ev.key === 'Escape' || ev.key === 'Tab') {
      ev.preventDefault();
      onclose(true);
    }
    // Keys must not reach the list or the window shortcuts behind the menu.
    ev.stopPropagation();
  }

  function run(action: () => void) {
    onclose(true);
    action();
  }
</script>

<div
  class="menu"
  role="menu"
  tabindex="-1"
  aria-label={label}
  bind:this={el}
  style:left="{left}px"
  style:top="{top}px"
  onkeydown={keydown}
  oncontextmenu={(e) => e.preventDefault()}
  data-testid="menu"
>
  {#each items as item, i (i)}
    {#if item === 'separator'}
      <div class="sep" role="separator"></div>
    {:else}
      <button
        role="menuitem"
        disabled={item.disabled}
        title={item.hint}
        data-testid={item.testid}
        onclick={() => run(item.action)}
      >
        <span class="label">{item.label}</span>
        {#if item.hint}<span class="key">{item.hint}</span>
        {:else if item.shortcut}<span class="key">{item.shortcut}</span>{/if}
      </button>
    {/if}
  {/each}
</div>

<style>
  .menu {
    position: fixed;
    z-index: 50;
    min-width: 200px;
    max-width: min(480px, calc(100vw - 8px));
    padding: 4px;
    border: 1px solid var(--border-strong);
    border-radius: 8px;
    background: var(--surface);
    box-shadow:
      0 8px 24px rgb(0 0 0 / 0.16),
      0 1px 3px rgb(0 0 0 / 0.1);
    font-size: 13px;
  }
  .menu:focus {
    outline: none;
  }
  button {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 24px;
    height: 26px;
    padding: 0 10px;
    border: 0;
    border-radius: 5px;
    background: none;
    text-align: left;
  }
  button:hover:not(:disabled),
  button:focus-visible {
    background: var(--selection-strong);
    color: var(--accent-text);
    outline: none;
  }
  button:disabled {
    color: var(--text-3);
  }
  .label {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .key {
    flex: none;
    color: var(--text-3);
    font-size: 12px;
  }
  button:hover:not(:disabled) .key,
  button:focus-visible .key {
    color: inherit;
    opacity: 0.8;
  }
  .sep {
    height: 1px;
    margin: 4px 6px;
    background: var(--border);
  }
</style>
