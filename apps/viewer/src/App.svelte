<script lang="ts">
  import { onMount } from 'svelte';
  import { api, toAppError, type AppError, type Entry, type FileInfo, type OpenedArchive, type Recent } from './lib/api';
  import { basename, join, normalizeInput, parent } from './lib/paths';
  import { int, size } from './lib/format';
  import { t } from './lib/strings';
  import { TreeNode, reveal } from './lib/tree.svelte';
  import FileList from './components/FileList.svelte';
  import PathBar, { type JumpResult } from './components/PathBar.svelte';
  import Preview from './components/Preview.svelte';
  import Tree from './components/Tree.svelte';
  import Welcome from './components/Welcome.svelte';

  type Banner = { tone: 'error' | 'warn' | 'info'; text: string; detail?: string };

  let archive = $state<OpenedArchive | null>(null);
  let root = $state<TreeNode | null>(null);
  let recent = $state<Recent[]>([]);
  let busy = $state(false);
  let banner = $state<Banner | null>(null);
  let dragOver = $state(false);
  let dir = $state('');
  let selectName = $state<string | null>(null);
  let selection = $state<{ path: string; info: FileInfo } | null>(null);
  /** Drops answers to stale `stat` calls when the selection moves quickly. */
  let selectSeq = 0;

  const ci = $derived(archive?.info.caseInsensitive ?? false);

  function showError(e: AppError, prefix?: string) {
    banner = { tone: 'error', text: prefix ? `${prefix}: ${t.errors[e.kind]}` : t.errors[e.kind], detail: e.message };
  }

  async function openWith(job: Promise<OpenedArchive | null>) {
    busy = true;
    try {
      const opened = await job;
      if (!opened) return;
      if (archive) await api.closeArchive(archive.id).catch(() => {});
      archive = opened;
      banner = null;
      dir = '';
      selection = null;
      selectName = null;
      const r = new TreeNode(basename(opened.info.path.replaceAll('\\', '/')), '', 0);
      root = r;
      r.expand(opened.id);
    } catch (e) {
      showError(toAppError(e), t.openTitle);
    } finally {
      busy = false;
      api.recentList().then((r) => (recent = r)).catch(() => {});
    }
  }

  const openPath = (path: string) => openWith(api.openArchive(path));
  const pick = () => openWith(api.pickArchive());

  async function closeCurrent() {
    if (archive) await api.closeArchive(archive.id).catch(() => {});
    archive = null;
    root = null;
    selection = null;
    recent = await api.recentList().catch(() => recent);
  }

  function navigate(path: string, select: string | null = null) {
    dir = path;
    selection = null;
    selectName = select;
    if (archive && root) reveal(root, archive.id, path, ci);
  }

  async function onselect(entry: Entry | null) {
    const seq = ++selectSeq;
    if (!entry || !archive) {
      selection = null;
      return;
    }
    const path = join(dir, entry.name);
    if (entry.kind === 'dir') {
      selection = { path, info: { kind: 'dir', len: null, preview: null } };
      return;
    }
    try {
      const info = await api.stat(archive.id, path);
      if (seq === selectSeq) selection = { path, info };
    } catch (e) {
      if (seq === selectSeq) showError(toAppError(e));
    }
  }

  async function jump(typed: string): Promise<JumpResult> {
    if (!archive) return 'error';
    const path = normalizeInput(typed);
    try {
      const info = await api.stat(archive.id, path);
      if (info.kind === 'dir') {
        navigate(path);
      } else {
        navigate(parent(path), basename(path));
        selection = { path, info };
      }
      return 'ok';
    } catch (e) {
      const err = toAppError(e);
      if (err.kind === 'not_found' || err.kind === 'not_a_directory') return 'not_found';
      if (err.kind === 'invalid_path') return 'invalid';
      showError(err);
      return 'error';
    }
  }

  function up() {
    if (dir !== '') navigate(parent(dir), basename(dir));
  }

  async function save() {
    if (!archive || !selection) return;
    try {
      const dest = await api.saveFile(archive.id, selection.path);
      if (dest) banner = { tone: 'info', text: t.saved(dest) };
    } catch (e) {
      showError(toAppError(e), t.saveAs);
    }
  }

  // The archive must not change while mapped (docs/viewer-plan.md §5): poll, and
  // close it with a warning once the file on disk differs from what was opened.
  $effect(() => {
    if (!archive) return;
    const id = archive.id;
    const timer = setInterval(() => {
      api.checkArchive(id).catch((e) => {
        const err = toAppError(e);
        if (err.kind === 'changed' || err.kind === 'unknown_archive') {
          closeCurrent();
          banner = { tone: 'warn', text: t.archiveChanged, detail: err.message };
        }
      });
    }, 5000);
    return () => clearInterval(timer);
  });

  onMount(() => {
    let unlisten: (() => void) | null = null;
    api.recentList().then((r) => (recent = r)).catch(() => {});
    api
      .onDrop(
        (paths) => {
          if (paths.length > 0) openPath(paths[0]);
        },
        (over) => (dragOver = over),
      )
      .then((u) => (unlisten = u))
      .catch(() => {});
    api
      .startupPath()
      .then((p) => {
        if (p) openPath(p);
      })
      .catch(() => {});
    return () => unlisten?.();
  });
</script>

<div class="app">
  <header class="toolbar">
    <button class="btn" onclick={pick} disabled={busy} data-testid="toolbar-open">{t.open}</button>
    {#if archive}
      <PathBar value={selection?.path ?? dir} canGoUp={dir !== ''} onjump={jump} onup={up} />
      {#if ci}
        <span class="badge" title={t.caseInsensitiveHint} data-testid="ci-badge">Aa {t.caseInsensitive}</span>
      {/if}
      <button class="btn quiet" onclick={closeCurrent}>{t.close}</button>
    {:else}
      <span class="title">{t.appName}</span>
    {/if}
  </header>

  {#if banner}
    <div class="banner {banner.tone}" role={banner.tone === 'info' ? 'status' : 'alert'} data-testid="banner">
      <span class="text">{banner.text}</span>
      {#if banner.detail}<span class="detail selectable">{banner.detail}</span>{/if}
      <button class="btn quiet small" onclick={() => (banner = null)}>{t.dismiss}</button>
    </div>
  {/if}

  {#if archive && root}
    <div class="main">
      <aside class="side">
        <div class="tree-scroll">
          <Tree {root} id={archive.id} current={dir} caseInsensitive={ci} onnavigate={(p) => navigate(p)} />
        </div>
        <section class="info" aria-label={t.archive} data-testid="archive-info">
          <h2>{t.archive}</h2>
          <dl>
            <dt>{t.archiveFile}</dt>
            <dd class="selectable path" title={archive.info.path}>{basename(archive.info.path.replaceAll('\\', '/'))}</dd>
            <dt>{t.archiveFiles}</dt>
            <dd class="num">{int(archive.info.fileCount)}</dd>
            <dt>{t.archiveSize}</dt>
            <dd class="num">{size(archive.info.archiveLength)}</dd>
            <dt>{t.archiveBlocks}</dt>
            <dd class="num">{int(archive.info.blockCount)}</dd>
            <dt>{t.archiveRoot}</dt>
            <dd class="num">{t.archiveRootValue(int(archive.info.rootOffset), size(archive.info.rootLength))}</dd>
            <dt>{t.archiveCase}</dt>
            <dd>{ci ? t.archiveCaseInsensitive : t.archiveCaseSensitive}</dd>
          </dl>
        </section>
      </aside>

      <section class="content">
        <div class="list-pane">
          <FileList
            id={archive.id}
            {dir}
            caseInsensitive={ci}
            {selectName}
            {onselect}
            onopendir={(e) => navigate(join(dir, e.name))}
            onup={up}
          />
        </div>
        <div class="preview-pane">
          {#if selection && selection.info.kind === 'file'}
            <Preview id={archive.id} path={selection.path} info={selection.info} onsave={save} />
          {:else if selection}
            <div class="empty">
              <span class="muted">{t.dirSelected}</span>
              <span class="mono selectable">{selection.path}</span>
            </div>
          {:else}
            <div class="empty faint">{t.noSelection}</div>
          {/if}
        </div>
      </section>
    </div>
  {:else}
    <Welcome {recent} {busy} onpick={pick} onopen={openPath} />
  {/if}

  {#if dragOver}
    <div class="drop" aria-hidden="true"><span>{t.dropHere}</span></div>
  {/if}
</div>

<style>
  .app {
    height: 100%;
    display: flex;
    flex-direction: column;
    position: relative;
  }
  .toolbar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    height: 44px;
    padding: 0 10px;
    border-bottom: 1px solid var(--border);
    background: var(--bg);
  }
  .title {
    font-weight: 600;
    color: var(--text-2);
  }
  .badge {
    flex: none;
    font-size: 11px;
    padding: 2px 8px;
    border-radius: 10px;
    border: 1px solid var(--border-strong);
    color: var(--text-2);
    background: var(--surface);
    cursor: help;
  }
  .banner {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 12px;
    border-bottom: 1px solid var(--border);
    font-size: 12px;
  }
  .banner .text {
    font-weight: 500;
  }
  .banner .detail {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    opacity: 0.8;
  }
  .banner .btn {
    margin-left: auto;
  }
  .banner.error {
    background: var(--danger-bg);
    color: var(--danger);
  }
  .banner.warn {
    background: var(--warn-bg);
    color: var(--warn-text);
  }
  .banner.info {
    background: var(--selection);
  }
  .main {
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: 264px minmax(0, 1fr);
  }
  .side {
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-right: 1px solid var(--border);
    background: var(--bg);
  }
  .tree-scroll {
    flex: 1;
    min-height: 0;
    overflow: auto;
  }
  .info {
    flex: none;
    border-top: 1px solid var(--border);
    padding: 10px 14px 12px;
    font-size: 12px;
  }
  .info h2 {
    margin: 0 0 4px;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
  }
  .info dl {
    margin: 0;
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    column-gap: 10px;
    row-gap: 2px;
  }
  .info dt {
    color: var(--text-3);
  }
  .info dd {
    margin: 0;
    text-align: right;
    white-space: nowrap;
  }
  .info .path {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .content {
    display: grid;
    grid-template-rows: minmax(0, 1.15fr) minmax(0, 1fr);
    min-height: 0;
  }
  .list-pane {
    min-height: 0;
    border-bottom: 1px solid var(--border);
  }
  .preview-pane {
    min-height: 0;
    background: var(--surface);
  }
  .empty {
    height: 100%;
    display: flex;
    flex-direction: column;
    gap: 4px;
    align-items: center;
    justify-content: center;
    padding: 24px;
    text-align: center;
  }
  .drop {
    position: absolute;
    inset: 8px;
    border: 2px dashed var(--accent);
    border-radius: 10px;
    background: color-mix(in srgb, var(--bg) 85%, transparent);
    display: grid;
    place-items: center;
    font-size: 15px;
    color: var(--accent);
    pointer-events: none;
  }
</style>
