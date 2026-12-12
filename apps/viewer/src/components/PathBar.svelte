<script lang="ts" module>
  export type JumpResult = 'ok' | 'not_found' | 'invalid' | 'error';
</script>

<script lang="ts">
  import { t } from '../lib/strings';

  let {
    value,
    canGoUp,
    onjump,
    onup,
  }: {
    /** The path shown when the user is not editing. */
    value: string;
    canGoUp: boolean;
    onjump: (typed: string) => Promise<JumpResult>;
    onup: () => void;
  } = $props();

  let text = $state('');
  let editing = $state(false);
  let status = $state<JumpResult>('ok');
  let input: HTMLInputElement | undefined = $state();

  // Follow navigation unless the user is typing.
  $effect(() => {
    const v = value;
    if (!editing) {
      text = v;
      status = 'ok';
    }
  });

  async function submit(ev: SubmitEvent) {
    ev.preventDefault();
    status = await onjump(text);
    if (status === 'ok') {
      editing = false;
      input?.blur();
    }
  }

  function onkeydown(ev: KeyboardEvent) {
    if (ev.key === 'Escape') {
      editing = false;
      text = value;
      status = 'ok';
      input?.blur();
    }
  }
</script>

<form class="bar" onsubmit={submit} data-testid="path-bar">
  <button type="button" class="btn quiet up" title={t.up} aria-label={t.up} disabled={!canGoUp} onclick={onup}>
    <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M8 13V3.5M3.5 8L8 3.5 12.5 8" /></svg>
  </button>
  <label class="field" class:bad={status !== 'ok'}>
    <span class="sr">{t.pathLabel}</span>
    <span class="slash" aria-hidden="true">/</span>
    <input
      bind:this={input}
      bind:value={text}
      oninput={() => {
        editing = true;
        status = 'ok';
      }}
      onblur={() => {
        if (status === 'ok') editing = false;
      }}
      {onkeydown}
      spellcheck="false"
      autocomplete="off"
      placeholder={t.pathPlaceholder}
      aria-invalid={status !== 'ok'}
      data-testid="path-input"
    />
    {#if status === 'not_found' || status === 'invalid'}
      <span class="msg" role="status" data-testid="path-status">
        {status === 'not_found' ? t.pathNotFound : t.pathInvalid}
      </span>
    {/if}
  </label>
</form>

<style>
  .bar {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 1;
    min-width: 0;
  }
  .up {
    width: 28px;
    padding: 0;
    justify-content: center;
  }
  .up svg {
    width: 14px;
    height: 14px;
  }
  .up path {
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
  .field.bad {
    border-color: var(--danger);
  }
  .field.bad:focus-within {
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--danger) 20%, transparent);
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
