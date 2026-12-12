<script lang="ts">
  import type { FileInfo } from '../lib/api';
  import { int, size } from '../lib/format';
  import { t } from '../lib/strings';

  let {
    info,
    dims,
    onsave,
  }: {
    /** null: nothing selected. */
    info: FileInfo | null;
    dims: string | null;
    onsave: () => void;
  } = $props();

  const len = $derived(info?.len ?? 0);
  const previewName = $derived(
    info?.preview === 'image' ? t.previewImage : info?.preview === 'text' ? t.previewText : t.previewBinary,
  );
  const hex = (n: number, digits: number) => n.toString(16).toUpperCase().padStart(digits, '0');
</script>

<aside class="details" aria-label={t.details} data-testid="details">
  <h2>{t.details}</h2>
  {#if !info}
    <p class="faint">{t.noDetails}</p>
  {:else}
    <dl>
      <dt>{t.detailPath}</dt>
      <dd class="selectable path" data-testid="detail-path">{info.path}</dd>
      <dt>{t.detailKind}</dt>
      <dd>{info.kind === 'dir' ? t.kindDir : t.kindFile}</dd>
      {#if info.kind === 'file'}
        <dt>{t.detailSize}</dt>
        <dd class="num">
          {#if len < 1024}{t.bytes(int(len))}{:else}{size(len)}&ensp;<span class="faint">{t.bytes(int(len))}</span>{/if}
        </dd>
        {#if info.offset !== null}
          <dt>{t.detailOffset}</dt>
          <dd class="num selectable" data-testid="detail-offset">
            {int(info.offset)}&ensp;<span class="faint mono">0x{hex(info.offset, 1)}</span>
          </dd>
        {/if}
        {#if info.crc32c !== null}
          <dt>{t.detailCrc}</dt>
          <dd class="mono selectable" data-testid="detail-crc">{hex(info.crc32c, 8)}</dd>
        {/if}
        {#if info.preview}
          <dt>{t.detailPreview}</dt>
          <dd>{previewName}</dd>
        {/if}
        {#if dims}
          <dt>{t.detailDimensions}</dt>
          <dd class="num" data-testid="dims">{dims}</dd>
        {/if}
      {/if}
    </dl>
    {#if info.kind === 'file'}
      <button class="btn" data-testid="save" onclick={onsave}>{t.saveAs}</button>
    {/if}
  {/if}
</aside>

<style>
  .details {
    height: 100%;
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
  p {
    margin: 0;
    font-size: 12px;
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
  .btn {
    align-self: flex-start;
  }
</style>
