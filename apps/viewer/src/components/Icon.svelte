<script lang="ts">
  // Two glyphs are all the app needs; inline SVG keeps them crisp and theme-aware.
  let { kind }: { kind: 'file' | 'dir' } = $props();
</script>

{#if kind === 'dir'}
  <svg class="icon dir" viewBox="0 0 16 16" aria-hidden="true">
    <path d="M1.5 4.2c0-.66.54-1.2 1.2-1.2h3.4l1.4 1.5h5.8c.66 0 1.2.54 1.2 1.2v6.6c0 .66-.54 1.2-1.2 1.2H2.7c-.66 0-1.2-.54-1.2-1.2V4.2z" />
  </svg>
{:else}
  <svg class="icon file" viewBox="0 0 16 16" aria-hidden="true">
    <path d="M3.5 1.5h6l3 3v10h-9z" />
    <path class="fold" d="M9.5 1.5v3h3" />
  </svg>
{/if}

<style>
  .icon {
    width: 16px;
    height: 16px;
    flex: none;
  }
  .dir path {
    fill: #7aa7d8;
    stroke: #4f86c2;
    stroke-width: 0.8;
  }
  .file path {
    fill: var(--surface);
    stroke: var(--text-3);
    stroke-width: 1;
    stroke-linejoin: round;
  }
  .file .fold {
    fill: none;
  }
</style>
