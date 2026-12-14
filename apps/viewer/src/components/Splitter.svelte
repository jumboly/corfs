<script lang="ts">
  import { BIG_STEP, STEP } from '../lib/layout';
  import { t } from '../lib/strings';

  let {
    orientation,
    size,
    min,
    max,
    sign,
    label,
    controls,
    testid,
    onresize,
    onreset,
    ontoggle,
    onstart,
    onend,
  }: {
    /** 'vertical': a vertical bar between two columns (drags along x). */
    orientation: 'vertical' | 'horizontal';
    /** Shown size of the pane it sizes, in px (0 = collapsed). */
    size: number;
    min: number;
    max: number;
    /** +1 when moving right/down grows the pane, -1 when it shrinks it. */
    sign: 1 | -1;
    label: string;
    controls: string;
    testid: string;
    /** The size the user asks for (may be below the minimum: that collapses). */
    onresize: (raw: number) => void;
    onreset: () => void;
    ontoggle: () => void;
    /** A pointer drag begins / ends (keyboard resizing has neither). */
    onstart?: () => void;
    onend?: () => void;
  } = $props();

  let dragging = $state(false);
  let startPos = 0;
  let startSize = 0;
  let pending: number | null = null;
  let frame = 0;

  const pos = (ev: PointerEvent) => (orientation === 'vertical' ? ev.clientX : ev.clientY);

  function down(ev: PointerEvent) {
    if (ev.button !== 0) return;
    ev.preventDefault();
    (ev.currentTarget as HTMLElement).setPointerCapture(ev.pointerId);
    (ev.currentTarget as HTMLElement).focus({ preventScroll: true });
    startPos = pos(ev);
    startSize = size;
    dragging = true;
    onstart?.();
    // A class on the root: the resize cursor everywhere (the pointer leaves the thin bar
    // while dragging) and no text selection, without touching any pane's own styles.
    document.documentElement.classList.add(orientation === 'vertical' ? 'resizing-col' : 'resizing-row');
  }

  function move(ev: PointerEvent) {
    if (!dragging) return;
    pending = startSize + (pos(ev) - startPos) * sign;
    // At most one layout per frame, however fast the pointer events come.
    if (!frame) {
      frame = requestAnimationFrame(() => {
        frame = 0;
        if (pending !== null) onresize(pending);
        pending = null;
      });
    }
  }

  function up(ev: PointerEvent) {
    if (!dragging) return;
    dragging = false;
    if (frame) cancelAnimationFrame(frame);
    frame = 0;
    if (pending !== null) onresize(pending);
    pending = null;
    (ev.currentTarget as HTMLElement).releasePointerCapture?.(ev.pointerId);
    document.documentElement.classList.remove('resizing-col', 'resizing-row');
    onend?.();
  }

  function keydown(ev: KeyboardEvent) {
    const grow = orientation === 'vertical' ? ['ArrowRight', 'ArrowLeft'] : ['ArrowDown', 'ArrowUp'];
    const step = ev.shiftKey ? BIG_STEP : STEP;
    if (ev.key === grow[0] || ev.key === grow[1]) {
      ev.preventDefault();
      const dir = (ev.key === grow[0] ? 1 : -1) * sign;
      // From collapsed, growing brings the pane back at its minimum.
      onresize(size === 0 && dir > 0 ? min : size + dir * step);
    } else if (ev.key === 'Home') {
      ev.preventDefault();
      onresize(0);
    } else if (ev.key === 'End') {
      ev.preventDefault();
      onresize(max);
    } else if (ev.key === 'Enter') {
      ev.preventDefault();
      ontoggle();
    }
  }
</script>

<!-- A focusable separator is an interactive widget (WAI-ARIA window splitter). -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<div
  class="splitter {orientation}"
  class:dragging
  class:collapsed={size === 0}
  role="separator"
  tabindex="0"
  aria-orientation={orientation}
  aria-label={label}
  aria-controls={controls}
  aria-valuenow={Math.round(size)}
  aria-valuemin={0}
  aria-valuemax={Math.round(Math.max(size, max))}
  title={t.splitterHint}
  data-testid={testid}
  onpointerdown={down}
  onpointermove={move}
  onpointerup={up}
  onpointercancel={up}
  ondblclick={onreset}
  onkeydown={keydown}
></div>

<style>
  .splitter {
    flex: none;
    position: relative;
    background: var(--border);
    z-index: 3;
    touch-action: none;
  }
  .splitter.vertical {
    width: 1px;
    cursor: col-resize;
  }
  .splitter.horizontal {
    height: 1px;
    cursor: row-resize;
  }
  /* A wider grab area than the 1px line, without taking layout space. */
  .splitter::before {
    content: '';
    position: absolute;
  }
  .vertical::before {
    inset: 0 -4px;
  }
  .horizontal::before {
    inset: -4px 0;
  }
  /* A collapsed pane's splitter sits at the window edge: grab area only inwards. */
  .vertical.collapsed::before {
    inset: 0 -6px 0 0;
  }
  .splitter::after {
    content: '';
    position: absolute;
    background: var(--accent);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  .vertical::after {
    inset: 0 -1px;
  }
  .horizontal::after {
    inset: -1px 0;
  }
  .splitter:hover::after,
  .splitter.dragging::after {
    opacity: 0.55;
    transition-delay: 0.15s;
  }
  .splitter.dragging::after {
    transition-delay: 0s;
  }
  .splitter:focus-visible {
    outline: none;
  }
  .splitter:focus-visible::after {
    opacity: 1;
    transition: none;
  }
  .vertical:focus-visible::after {
    inset: 0 -1px;
  }
</style>
