<script lang="ts">
  import { api, toAppError, type AppError, type ArchiveId, type FileInfo } from '../lib/api';
  import { decodeHead, hexDump, int, size } from '../lib/format';
  import { basename } from '../lib/paths';
  import { t } from '../lib/strings';

  let {
    id,
    path,
    info,
    onsave,
  }: {
    id: ArchiveId;
    path: string;
    info: FileInfo;
    onsave: () => void;
  } = $props();

  /** Text preview: the first 64 KiB (the backend checked UTF-8 on the same prefix). */
  const TEXT_BYTES = 64 * 1024;
  /** Hex dump: the first 4 KiB (256 lines) is plenty to recognise a format. */
  const HEX_BYTES = 4 * 1024;
  /** Images up to this size load on selection; larger ones wait for a click. */
  const IMAGE_AUTO = 16 * 1024 * 1024;
  /** The scheme refuses whole-file bodies above this (protocol.rs MAX_BODY). */
  const IMAGE_MAX = 256 * 1024 * 1024;

  let body = $state<string | null>(null);
  let error = $state<AppError | null>(null);
  let imageWanted = $state(false);
  let imageError = $state(false);
  let dims = $state<string | null>(null);

  const len = $derived(info.len ?? 0);
  const truncated = $derived(
    info.preview === 'text' ? len > TEXT_BYTES : info.preview === 'binary' ? len > HEX_BYTES : false,
  );

  $effect(() => {
    // Reset for every newly selected file; a late answer for an old one is dropped.
    const p = path;
    const kind = info.preview;
    body = null;
    error = null;
    dims = null;
    imageError = false;
    imageWanted = kind === 'image' && len <= IMAGE_AUTO;
    if (kind !== 'text' && kind !== 'binary') return;
    let live = true;
    const n = kind === 'text' ? TEXT_BYTES : HEX_BYTES;
    api
      .readHead(id, p, n, kind === 'text')
      .then((b) => {
        if (live) body = kind === 'text' ? decodeHead(b) : hexDump(b);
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
    dims = `${int(img.naturalWidth)} × ${int(img.naturalHeight)}`;
  }

  const previewName = $derived(
    info.preview === 'image' ? t.previewImage : info.preview === 'text' ? t.previewText : t.previewBinary,
  );
</script>

<div class="preview" data-testid="preview" data-kind={info.preview}>
  <div class="pane">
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
          <img src={api.fileUrl(id, path)} alt={basename(path)} {onload} onerror={() => (imageError = true)} />
        </div>
      {/if}
    {:else if error}
      <div class="state error" role="alert">
        <span>{t.errors[error.kind]}</span><span class="faint small">{error.message}</span>
      </div>
    {:else if body === null}
      <div class="state faint">{t.loading}</div>
    {:else}
      {#if truncated}
        <div class="notice" data-testid="head-only">
          {t.previewHeadOnly(info.preview === 'text' ? size(TEXT_BYTES) : size(HEX_BYTES))}
        </div>
      {/if}
      <pre class="body mono selectable" class:hex={info.preview === 'binary'} data-testid="preview-body">{body}</pre>
    {/if}
  </div>

  <aside class="details" aria-label={t.details}>
    <h2>{t.details}</h2>
    <dl>
      <dt>{t.detailPath}</dt>
      <dd class="selectable path" data-testid="detail-path">{path}</dd>
      <dt>{t.detailSize}</dt>
      <dd class="num">
        {#if len < 1024}{t.bytes(int(len))}{:else}{size(len)}&ensp;<span class="faint">{t.bytes(int(len))}</span>{/if}
      </dd>
      <dt>{t.detailPreview}</dt>
      <dd>{previewName}</dd>
      {#if dims}
        <dt>{t.detailDimensions}</dt>
        <dd class="num" data-testid="dims">{dims}</dd>
      {/if}
    </dl>
    <button class="btn" data-testid="save" onclick={onsave}>{t.saveAs}</button>
  </aside>
</div>

<style>
  .preview {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 272px;
    height: 100%;
    min-height: 0;
  }
  .pane {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    background: var(--surface);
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
  .notice {
    flex: none;
    padding: 6px 14px;
    font-size: 12px;
    background: var(--warn-bg);
    color: var(--warn-text);
    border-bottom: 1px solid var(--border);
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
  .checker img {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
    /* Transparency shows as a checkerboard, not as the panel colour. */
    background-color: var(--check-a);
    background-image: conic-gradient(var(--check-b) 25%, transparent 0 50%, var(--check-b) 0 75%, transparent 0);
    background-size: 16px 16px;
    box-shadow: 0 0 0 1px var(--border);
    image-rendering: auto;
  }
  .details {
    border-left: 1px solid var(--border);
    padding: 12px 16px 16px;
    overflow: auto;
    background: var(--bg);
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  h2 {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
  }
  dl {
    margin: 0;
    display: grid;
    gap: 2px;
  }
  dt {
    font-size: 11px;
    color: var(--text-3);
    margin-top: 6px;
  }
  dd {
    margin: 0;
  }
  .path {
    font-family: var(--mono);
    font-size: 12px;
    overflow-wrap: anywhere;
  }
  .details .btn {
    align-self: flex-start;
  }
</style>
