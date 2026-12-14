<script lang="ts">
  import type { Recent } from '../lib/api';
  import { archiveName, isUrl } from '../lib/paths';
  import { t } from '../lib/strings';

  let {
    recent,
    busy,
    onpick,
    onurl,
    onopen,
  }: {
    recent: Recent[];
    busy: boolean;
    onpick: () => void;
    onurl: () => void;
    onopen: (path: string) => void;
  } = $props();

  // Local paths may use either separator; the name is what people recognise. A URL is
  // shown as its last segment, and where it is up to that segment.
  const fileName = archiveName;
  const folder = (p: string) =>
    isUrl(p)
      ? p.slice(0, p.lastIndexOf('/'))
      : p.slice(0, Math.max(0, p.length - fileName(p).length - 1));
</script>

<div class="welcome" data-testid="welcome">
  <div class="card">
    <svg class="mark" viewBox="0 0 48 48" aria-hidden="true">
      <rect x="4" y="4" width="40" height="40" rx="10" />
      <rect class="bar a" x="13" y="14" width="22" height="4" rx="2" />
      <rect class="bar" x="13" y="22" width="22" height="4" rx="2" />
      <rect class="bar" x="13" y="30" width="22" height="4" rx="2" />
    </svg>
    <h1>{t.welcomeTitle}</h1>
    <p class="muted">{t.welcomeBody}</p>
    <div class="actions">
      <button class="btn primary" onclick={onpick} disabled={busy} data-testid="open-button">
        {busy ? t.opening : t.open}
      </button>
      <button class="btn" onclick={onurl} disabled={busy} data-testid="open-url-button">{t.openUrl}</button>
    </div>

    <section class="recent" aria-label={t.recent}>
      <h2>{t.recent}</h2>
      {#if recent.length === 0}
        <p class="faint">{t.recentEmpty}</p>
      {:else}
        <ul>
          {#each recent as r (r.path)}
            <li>
              <button
                class="item"
                class:missing={!r.exists}
                disabled={!r.exists || busy}
                onclick={() => onopen(r.path)}
                title={r.path}
                data-testid="recent-item"
              >
                <span class="name">{fileName(r.path)}</span>
                <span class="where">{r.exists ? folder(r.path) : `${t.recentMissing} · ${folder(r.path)}`}</span>
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  </div>
</div>

<style>
  .welcome {
    height: 100%;
    display: grid;
    place-items: center;
    padding: 24px;
    overflow: auto;
  }
  .card {
    width: min(520px, 100%);
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
  }
  .mark {
    width: 56px;
    height: 56px;
    margin-bottom: 12px;
  }
  .mark rect {
    fill: var(--accent);
  }
  .mark .bar {
    fill: var(--surface);
  }
  .mark .bar.a {
    opacity: 0.7;
  }
  h1 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 6px;
  }
  p {
    margin: 0 0 18px;
    max-width: 400px;
  }
  .actions {
    display: flex;
    gap: 8px;
  }
  .recent {
    width: 100%;
    margin-top: 32px;
    text-align: left;
  }
  h2 {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
    margin: 0 0 6px;
    padding: 0 10px;
  }
  .recent p {
    padding: 0 10px;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--surface);
    overflow: hidden;
  }
  li + li {
    border-top: 1px solid var(--border);
  }
  .item {
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 1px;
    padding: 8px 12px;
    border: 0;
    background: none;
    text-align: left;
  }
  .item:hover:not(:disabled) {
    background: var(--hover);
  }
  .item .name {
    font-weight: 500;
  }
  .item .where {
    font-size: 12px;
    color: var(--text-3);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .item.missing .name {
    color: var(--text-3);
    text-decoration: line-through;
    text-decoration-color: var(--border-strong);
  }
</style>
