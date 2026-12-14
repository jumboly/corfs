<script lang="ts">
  import { api, toAppError, type AppError, type ArchiveId, type Picked, type TaskId } from '../lib/api';
  import { t } from '../lib/strings';
  import { middleTruncate } from '../lib/tasks';
  import Dialog from './Dialog.svelte';

  let {
    id,
    dir,
    defaultName,
    onclose,
    onstarted,
  }: {
    id: ArchiveId;
    /** '' = the whole archive. */
    dir: string;
    /** The new folder's name to suggest (the archive's or the folder's name). */
    defaultName: string;
    onclose: () => void;
    onstarted: (id: TaskId) => void;
  } = $props();

  let parent = $state<Picked | null>(null);
  // svelte-ignore state_referenced_locally
  let name = $state(defaultName);
  let error = $state<AppError | null>(null);
  let working = $state(false);

  // Shown as the OS writes paths (the picked folder tells which separator it uses).
  const target = $derived.by(() => {
    if (!parent) return null;
    const n = name;
    if (n === '') return parent.path;
    const sep = parent.path.includes('\\') && !parent.path.includes('/') ? '\\' : '/';
    return parent.path.endsWith(sep) ? parent.path + n : `${parent.path}${sep}${n}`;
  });

  async function choose() {
    error = null;
    try {
      const p = await api.pickFolder('extract_parent');
      if (p) parent = p;
    } catch (e) {
      error = toAppError(e);
    }
  }

  async function start() {
    if (!parent) return;
    working = true;
    error = null;
    try {
      onstarted(await api.startExtract(id, dir, parent.token, name));
    } catch (e) {
      error = toAppError(e);
    } finally {
      working = false;
    }
  }
</script>

<Dialog title={dir === '' ? t.extractTitleAll : t.extractTitleDir(dir)} testid="extract-dialog" {onclose}>
  <div class="grid">
    <span class="label">{t.extractParent}</span>
    <div class="pick">
      <span class="path mono selectable" class:none={!parent} title={parent?.path} data-testid="extract-parent">
        {parent ? middleTruncate(parent.path, 60) : t.notChosen}
      </span>
      <button class="btn" onclick={choose} data-autofocus data-testid="extract-choose">
        {parent ? t.chooseAgain : t.choose}
      </button>
    </div>

    <label class="label" for="extract-name">{t.extractName}</label>
    <div>
      <input
        id="extract-name"
        class="input"
        bind:value={name}
        spellcheck="false"
        autocomplete="off"
        data-testid="extract-name"
        onkeydown={(e) => {
          if (e.key === 'Enter' && parent) start();
        }}
      />
      <p class="hint faint">{t.extractNameHint}</p>
    </div>

    <span class="label">{t.extractTarget}</span>
    <span class="target mono selectable" data-testid="extract-target">{target ?? '—'}</span>
  </div>
  <p class="rule faint">{t.extractRule}</p>

  {#if error}
    <div class="error" role="alert" data-testid="extract-error">
      <div>{t.errors[error.kind]}</div>
      <div class="detail selectable">{error.message}</div>
    </div>
  {/if}

  {#snippet footer()}
    <button class="btn" onclick={onclose}>{t.cancel}</button>
    <button class="btn primary" onclick={start} disabled={!parent || working} data-testid="extract-start">
      {t.extractStart}
    </button>
  {/snippet}
</Dialog>

<style>
  .grid {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    column-gap: 14px;
    row-gap: 10px;
    align-items: start;
  }
  .label {
    padding-top: 5px;
    color: var(--text-2);
  }
  .pick {
    display: flex;
    gap: 8px;
    align-items: center;
    min-width: 0;
  }
  .path,
  .input {
    flex: 1;
    min-width: 0;
    height: 28px;
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .input {
    width: 100%;
    font: inherit;
    color: inherit;
    background: var(--surface);
    border-color: var(--border-strong);
  }
  .path.none {
    color: var(--text-3);
    font-family: var(--font);
  }
  .target {
    padding-top: 5px;
    overflow-wrap: anywhere;
  }
  .hint {
    margin: 4px 0 0;
    font-size: 12px;
  }
  .rule {
    margin: 14px 0 0;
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
