<script lang="ts">
  import { api, toAppError, type AppError, type OpenedArchive } from '../lib/api';
  import { t } from '../lib/strings';
  import Dialog from './Dialog.svelte';

  let {
    onclose,
    onopened,
  }: {
    onclose: () => void;
    onopened: (a: OpenedArchive) => void;
  } = $props();

  let url = $state('');
  let error = $state<AppError | null>(null);
  let working = $state(false);

  // The dialog stays open on failure so that a typo can be fixed in place; the backend
  // (not this form) decides what is a URL it can open.
  async function open() {
    if (url.trim() === '' || working) return;
    working = true;
    error = null;
    try {
      onopened(await api.openUrl(url));
    } catch (e) {
      error = toAppError(e);
    } finally {
      working = false;
    }
  }
</script>

<Dialog title={t.urlTitle} testid="url-dialog" {onclose} width={560}>
  <label class="label" for="url-input">{t.urlLabel}</label>
  <input
    id="url-input"
    class="input mono"
    type="url"
    bind:value={url}
    placeholder={t.urlPlaceholder}
    spellcheck="false"
    autocomplete="off"
    data-autofocus
    data-testid="url-input"
    onkeydown={(e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        open();
      }
    }}
  />
  <p class="hint faint">{t.urlHint}</p>

  {#if error}
    <div class="error" role="alert" data-testid="url-error">
      <div>{t.errors[error.kind]}</div>
      <div class="detail selectable">{error.message}</div>
    </div>
  {/if}

  {#snippet footer()}
    <button class="btn" onclick={onclose}>{t.cancel}</button>
    <button class="btn primary" onclick={open} disabled={url.trim() === '' || working} data-testid="url-open">
      {working ? t.opening : t.urlOpen}
    </button>
  {/snippet}
</Dialog>

<style>
  .label {
    display: block;
    margin-bottom: 4px;
    color: var(--text-2);
  }
  .input {
    width: 100%;
    height: 28px;
    padding: 4px 8px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    color: inherit;
  }
  .hint {
    margin: 6px 0 0;
    font-size: 12px;
  }
  .error {
    margin-top: 12px;
    padding: 8px 10px;
    border-radius: var(--radius);
    background: var(--danger-bg);
    color: var(--danger);
    font-size: 12px;
  }
  .detail {
    margin-top: 2px;
    overflow-wrap: anywhere;
    opacity: 0.9;
  }
</style>
