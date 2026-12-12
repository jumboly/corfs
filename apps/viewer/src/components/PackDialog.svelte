<script lang="ts">
  import { api, toAppError, type AppError, type DedupChoice, type Picked, type TaskId } from '../lib/api';
  import { t } from '../lib/strings';
  import { middleTruncate } from '../lib/tasks';
  import Dialog from './Dialog.svelte';

  let {
    source: initialSource = null,
    onclose,
    onstarted,
  }: {
    /** A folder dropped onto the window. */
    source?: Picked | null;
    onclose: () => void;
    onstarted: (id: TaskId) => void;
  } = $props();

  // svelte-ignore state_referenced_locally
  let source = $state<Picked | null>(initialSource);
  let dest = $state<Picked | null>(null);
  let dedup = $state<DedupChoice>('none');
  let ci = $state(false);
  let error = $state<AppError | null>(null);
  let working = $state(false);

  const choices: DedupChoice[] = ['none', 'directory', 'archive'];

  async function chooseSource() {
    error = null;
    try {
      const p = await api.pickFolder('pack_source');
      if (p) source = p;
    } catch (e) {
      error = toAppError(e);
    }
  }

  async function chooseDest() {
    error = null;
    try {
      const p = await api.pickPackDest(`${source?.name || 'archive'}.corfs`);
      if (p) dest = p;
    } catch (e) {
      error = toAppError(e);
    }
  }

  async function start() {
    if (!source || !dest) return;
    working = true;
    error = null;
    try {
      const id = await api.startPack(source.token, dest.token, { dedup, caseInsensitive: ci });
      onstarted(id);
    } catch (e) {
      error = toAppError(e);
    } finally {
      working = false;
    }
  }
</script>

<Dialog title={t.packTitle} testid="pack-dialog" {onclose}>
  <div class="grid">
    <span class="label">{t.packSource}</span>
    <div class="pick">
      <span class="path mono selectable" class:none={!source} title={source?.path} data-testid="pack-source">
        {source ? middleTruncate(source.path, 60) : t.notChosen}
      </span>
      <button class="btn" onclick={chooseSource} data-testid="pack-choose-source" data-autofocus={!source || undefined}>
        {source ? t.chooseAgain : t.choose}
      </button>
    </div>

    <span class="label">{t.packDest}</span>
    <div class="pick">
      <span class="path mono selectable" class:none={!dest} title={dest?.path} data-testid="pack-dest">
        {dest ? middleTruncate(dest.path, 60) : t.notChosen}
      </span>
      <button class="btn" onclick={chooseDest} data-testid="pack-choose-dest" data-autofocus={(source && !dest) || undefined}>
        {dest ? t.chooseAgain : t.choose}
      </button>
    </div>
    <span></span>
    <p class="hint faint">{t.packDestHint}</p>

    <span class="label" id="dedup-label">{t.packDedup}</span>
    <div class="options" role="radiogroup" aria-labelledby="dedup-label">
      {#each choices as c (c)}
        <label class="option">
          <input type="radio" name="dedup" value={c} bind:group={dedup} data-testid="dedup-{c}" />
          <span>
            <span class="opt-label">{t.dedup[c].label}</span>
            <span class="hint faint">{t.dedup[c].hint}</span>
          </span>
        </label>
      {/each}
    </div>

    <span></span>
    <label class="option">
      <input type="checkbox" bind:checked={ci} data-testid="pack-ci" />
      <span>
        <span class="opt-label">{t.packCi}</span>
        <span class="hint faint">{t.packCiHint}</span>
      </span>
    </label>
  </div>

  {#if error}
    <div class="error" role="alert" data-testid="pack-error">
      <div>{t.errors[error.kind]}</div>
      <div class="detail selectable">{error.message}</div>
    </div>
  {/if}

  {#snippet footer()}
    <button class="btn" onclick={onclose}>{t.cancel}</button>
    <button class="btn primary" onclick={start} disabled={!source || !dest || working} data-testid="pack-start">
      {t.packStart}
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
  .path {
    flex: 1;
    min-width: 0;
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    text-align: left;
  }
  .path.none {
    color: var(--text-3);
    font-family: var(--font);
  }
  .hint {
    display: block;
    margin: 0;
    font-size: 12px;
  }
  p.hint {
    margin-top: -6px;
  }
  .options {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .option {
    display: flex;
    gap: 8px;
    align-items: flex-start;
  }
  .option input {
    margin: 3px 0 0;
    accent-color: var(--accent);
  }
  .opt-label {
    display: block;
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
