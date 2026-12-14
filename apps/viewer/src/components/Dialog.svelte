<script lang="ts">
  import { onMount, tick, type Snippet } from 'svelte';

  let {
    title,
    testid,
    onclose,
    children,
    footer,
    width = 520,
  }: {
    title: string;
    testid: string;
    /** Esc, the backdrop or a close button. */
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
    width?: number;
  } = $props();

  let el: HTMLDivElement | undefined = $state();
  const titleId = `dialog-title-${Math.random().toString(36).slice(2)}`;

  const focusables = () =>
    [
      ...(el?.querySelectorAll<HTMLElement>(
        'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea, [tabindex]:not([tabindex="-1"])',
      ) ?? []),
    ].filter((e) => !e.closest('[hidden]'));

  onMount(() => {
    // Back to where the user was when the dialog goes.
    const before = document.activeElement as HTMLElement | null;
    tick().then(() => {
      const auto = el?.querySelector<HTMLElement>('[data-autofocus]');
      (auto ?? focusables()[0] ?? el)?.focus();
    });
    return () => before?.focus?.();
  });

  function keydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      onclose();
    } else if (ev.key === 'Tab') {
      // Focus stays inside the dialog.
      const f = focusables();
      if (f.length === 0) {
        ev.preventDefault();
        return;
      }
      const i = f.indexOf(document.activeElement as HTMLElement);
      if (ev.shiftKey && (i <= 0)) {
        ev.preventDefault();
        f[f.length - 1].focus();
      } else if (!ev.shiftKey && i === f.length - 1) {
        ev.preventDefault();
        f[0].focus();
      }
    }
    // The window's shortcuts and the list behind must not see the keys.
    ev.stopPropagation();
  }
</script>

<div class="backdrop" role="presentation" onpointerdown={(e) => e.target === e.currentTarget && onclose()}>
  <div
    class="dialog"
    role="dialog"
    aria-modal="true"
    aria-labelledby={titleId}
    tabindex="-1"
    bind:this={el}
    style:width="min({width}px, calc(100vw - 32px))"
    onkeydown={keydown}
    data-testid={testid}
  >
    <h2 id={titleId}>{title}</h2>
    <div class="body">{@render children()}</div>
    {#if footer}<div class="footer">{@render footer()}</div>{/if}
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    display: grid;
    place-items: center;
    background: rgb(0 0 0 / 0.22);
  }
  .dialog {
    max-height: calc(100vh - 48px);
    display: flex;
    flex-direction: column;
    border: 1px solid var(--border-strong);
    border-radius: 10px;
    background: var(--surface);
    box-shadow:
      0 18px 48px rgb(0 0 0 / 0.22),
      0 2px 6px rgb(0 0 0 / 0.12);
  }
  .dialog:focus {
    outline: none;
  }
  h2 {
    margin: 0;
    padding: 16px 20px 4px;
    font-size: 15px;
    font-weight: 600;
  }
  .body {
    padding: 8px 20px 12px;
    overflow: auto;
    min-height: 0;
  }
  .footer {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    padding: 12px 20px 16px;
    border-top: 1px solid var(--border);
  }
</style>
