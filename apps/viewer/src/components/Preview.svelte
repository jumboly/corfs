<script lang="ts">
  import { api, toAppError, type AppError, type ArchiveId, type FileInfo, type TextEncoding } from '../lib/api';
  import { hexDump, int, size } from '../lib/format';
  import { basename } from '../lib/paths';
  import { prefs } from '../lib/prefs.svelte';
  import { ENCODINGS, decodeText } from '../lib/textdecode';
  import { t } from '../lib/strings';

  let {
    id,
    info,
    large = false,
    ondims,
  }: {
    id: ArchiveId;
    info: FileInfo;
    /** Quick Look: the image fills the window. */
    large?: boolean;
    ondims?: (dims: string | null) => void;
  } = $props();

  /** Text preview: the first 64 KiB (the backend classified the same prefix). */
  const TEXT_BYTES = 64 * 1024;
  /** Hex dump: the first 4 KiB (256 lines) is plenty to recognise a format. */
  const HEX_BYTES = 4 * 1024;
  /** Images up to this size load on selection; larger ones wait for a click. */
  const IMAGE_AUTO = 16 * 1024 * 1024;
  /** The scheme refuses whole-file bodies above this (protocol.rs MAX_BODY). */
  const IMAGE_MAX = 256 * 1024 * 1024;

  let bytes = $state<Uint8Array | null>(null);
  let error = $state<AppError | null>(null);
  let imageWanted = $state(false);
  let imageError = $state(false);

  const len = $derived(info.len ?? 0);
  const truncated = $derived(
    info.preview === 'text' ? len > TEXT_BYTES : info.preview === 'binary' ? len > HEX_BYTES : false,
  );
  const encoding = $derived<TextEncoding>(prefs.encoding === 'auto' ? (info.encoding ?? 'utf-8') : prefs.encoding);
  const body = $derived.by(() => {
    if (!bytes) return null;
    return info.preview === 'text' ? decodeText(bytes, encoding, truncated) : hexDump(bytes);
  });

  $effect(() => {
    // Reset for every newly selected file; a late answer for an old one is dropped.
    const p = info.path;
    const kind = info.preview;
    bytes = null;
    error = null;
    imageError = false;
    imageWanted = kind === 'image' && (info.len ?? 0) <= IMAGE_AUTO;
    ondims?.(null);
    if (kind !== 'text' && kind !== 'binary') return;
    let live = true;
    api
      .readHead(id, p, kind === 'text' ? TEXT_BYTES : HEX_BYTES)
      .then((b) => {
        if (live) bytes = b;
      })
      .catch((e) => {
        if (live) error = toAppError(e);
      });
    return () => {
      live = false;
    };
  });

  function onload(ev: Event) {
    const img = ev.currentTarget as HTMLImageElement;
    ondims?.(`${int(img.naturalWidth)} × ${int(img.naturalHeight)}`);
  }

  function pick(ev: Event) {
    prefs.encoding = (ev.currentTarget as HTMLSelectElement).value as 'auto' | TextEncoding;
  }
</script>

<div class="preview" class:large data-testid="preview" data-kind={info.preview}>
  {#if info.preview === 'text' && len > 0}
    <div class="bar">
      <label class="enc">
        <span>{t.encoding}</span>
        <select value={prefs.encoding} onchange={pick} data-testid="encoding">
          <option value="auto">{t.encodingAuto(t.encodingNames[info.encoding ?? 'utf-8'])}</option>
          {#each ENCODINGS as e (e)}
            <option value={e}>{t.encodingNames[e]}</option>
          {/each}
        </select>
      </label>
      {#if truncated}
        <span class="head-only" data-testid="head-only">{t.previewHeadOnly(size(TEXT_BYTES))}</span>
      {/if}
    </div>
  {:else if info.preview === 'binary' && truncated && body !== null}
    <div class="bar">
      <span class="head-only" data-testid="head-only">{t.previewHeadOnly(size(HEX_BYTES))}</span>
    </div>
  {/if}

  {#if len === 0}
    <div class="state faint">{t.previewEmptyFile}</div>
  {:else if info.preview === 'image'}
    {#if len > IMAGE_MAX}
      <div class="state muted">{t.previewImageTooLarge}</div>
    {:else if !imageWanted}
      <div class="state">
        <span class="muted">{t.previewImageLarge(size(len))}</span>
        <button class="btn" data-testid="load-image" onclick={() => (imageWanted = true)}>{t.previewImageLoad}</button>
      </div>
    {:else if imageError}
      <div class="state muted">{t.previewImageError}</div>
    {:else}
      <div class="checker">
        <img src={api.fileUrl(id, info.path)} alt={basename(info.path)} {onload} onerror={() => (imageError = true)} />
      </div>
    {/if}
  {:else if error}
    <div class="state error" role="alert">
      <span>{t.errors[error.kind]}</span><span class="faint small">{error.message}</span>
    </div>
  {:else if body === null}
    <div class="state faint">{t.loading}</div>
  {:else}
    <pre class="body mono selectable" class:hex={info.preview === 'binary'} data-testid="preview-body">{body}</pre>
  {/if}
</div>

<style>
  .preview {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-width: 0;
    min-height: 0;
    background: var(--surface);
  }
  .bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 30px;
    padding: 3px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--bg);
    font-size: 12px;
  }
  .enc {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--text-2);
  }
  select {
    font: inherit;
    color: var(--text);
    height: 22px;
    padding: 0 4px;
    border: 1px solid var(--border-strong);
    border-radius: 5px;
    background: var(--surface);
  }
  .head-only {
    padding: 1px 8px;
    border-radius: 10px;
    background: var(--warn-bg);
    color: var(--warn-text);
  }
  .state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 10px;
    padding: 24px;
    text-align: center;
  }
  .state.error {
    color: var(--danger);
  }
  .small {
    font-size: 12px;
  }
  .body {
    flex: 1;
    margin: 0;
    padding: 12px 14px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    line-height: 1.55;
    tab-size: 4;
  }
  .body.hex {
    white-space: pre;
    overflow-wrap: normal;
    color: var(--text-2);
  }
  .checker {
    flex: 1;
    min-height: 0;
    display: grid;
    place-items: center;
    padding: 16px;
    overflow: auto;
  }
  .large .checker {
    padding: 24px;
    overflow: hidden;
  }
  .checker img {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
    /* Transparency shows as a checkerboard, not as the panel colour. */
    background-color: var(--check-a);
    background-image: conic-gradient(var(--check-b) 25%, transparent 0 50%, var(--check-b) 0 75%, transparent 0);
    background-size: 16px 16px;
    box-shadow: 0 0 0 1px var(--border);
  }
  .large .checker img {
    /* Fitted to the window (never cropped); the checkerboard stays behind the image. */
    box-shadow: 0 2px 16px rgb(0 0 0 / 0.25);
  }
</style>
