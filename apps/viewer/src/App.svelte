<script lang="ts">
  import { onMount } from 'svelte';
  import { api, toAppError, type AppError, type Entry, type FileInfo, type OpenedArchive, type Recent } from './lib/api';
  import { basename, join, normalizeInput, parent } from './lib/paths';
  import { int, size } from './lib/format';
  import { t } from './lib/strings';
  import { TreeNode, reveal } from './lib/tree.svelte';
  import { History } from './lib/history';
  import { DEFAULT_LAYOUT, MIN, applyDrag, fit, resetSplitter, shownSize, toggleSplitter, type SplitterId } from './lib/layout';
  import { flushSettings, loadSettings, saveLayout, saveSession } from './lib/settings';
  import { prefs } from './lib/prefs.svelte';
  import { copyText } from './lib/clipboard';
  import Details from './components/Details.svelte';
  import FileList from './components/FileList.svelte';
  import Menu, { type MenuItem } from './components/Menu.svelte';
  import PathBar, { type JumpResult } from './components/PathBar.svelte';
  import Preview from './components/Preview.svelte';
  import QuickLook from './components/QuickLook.svelte';
  import Splitter from './components/Splitter.svelte';
  import Tree from './components/Tree.svelte';
  import Welcome from './components/Welcome.svelte';

  type Banner = { tone: 'error' | 'warn' | 'info'; text: string; detail?: string };
  type Selection = { info: FileInfo };

  let archive = $state<OpenedArchive | null>(null);
  let root = $state<TreeNode | null>(null);
  let recent = $state<Recent[]>([]);
  let busy = $state(false);
  let banner = $state<Banner | null>(null);
  let toast = $state<string | null>(null);
  let toastTimer: ReturnType<typeof setTimeout> | undefined;
  let dragOver = $state(false);
  let dir = $state('');
  let selectRequest = $state<{ name: string } | null>(null);
  let selection = $state<Selection | null>(null);
  let dims = $state<string | null>(null);
  let quickLook = $state(false);
  let menu = $state<{ x: number; y: number; items: MenuItem[] } | null>(null);
  let layout = $state({ ...DEFAULT_LAYOUT });
  let mainWidth = $state(1000);
  let mainHeight = $state(700);
  let history = $state<History | null>(null);
  let historyVersion = $state(0);
  let pathBar: PathBar | undefined = $state();
  let fileList: FileList | undefined = $state();
  /** Drops answers to stale `stat` calls when the selection moves quickly. */
  let selectSeq = 0;

  const ci = $derived(archive?.info.caseInsensitive ?? false);
  const archiveName = $derived(archive ? basename(archive.info.path.replaceAll('\\', '/')) : '');
  const fitted = $derived(fit(mainWidth, mainHeight, layout));
  const canBack = $derived.by(() => {
    void historyVersion;
    return history?.canBack ?? false;
  });
  const canForward = $derived.by(() => {
    void historyVersion;
    return history?.canForward ?? false;
  });

  function showError(e: AppError, prefix?: string) {
    banner = { tone: 'error', text: prefix ? `${prefix}: ${t.errors[e.kind]}` : t.errors[e.kind], detail: e.message };
  }

  function showToast(text: string) {
    toast = text;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => (toast = null), 2400);
  }

  /** Opens an archive; `place` is where to go in it (restoring the last session). */
  async function openWith(job: Promise<OpenedArchive | null>, place?: { dir: string; select: string | null }) {
    busy = true;
    try {
      const opened = await job;
      if (!opened) return;
      if (archive) await api.closeArchive(archive.id).catch(() => {});
      archive = opened;
      banner = null;
      selection = null;
      quickLook = false;
      const r = new TreeNode(basename(opened.info.path.replaceAll('\\', '/')), '', 0);
      root = r;
      r.expand(opened.id);
      let start = { dir: '', select: null as string | null };
      if (place) {
        // The directory may not be there in this archive any more (or never was).
        const at = await api.stat(opened.id, place.dir).catch(() => null);
        if (at?.kind === 'dir') start = { dir: at.path, select: place.select };
        else banner = { tone: 'warn', text: t.restoreDirMissing(place.dir) };
      }
      history = new History(start);
      historyVersion++;
      go(start.dir, start.select, false);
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
    history = null;
    quickLook = false;
    saveSession(null);
    recent = await api.recentList().catch(() => recent);
  }

  /** Shows `path`, selecting `select` in it; `record` adds a history entry. */
  function go(path: string, select: string | null = null, record = true) {
    if (record && history) {
      history.push({ dir: path, select });
      historyVersion++;
    }
    dir = path;
    selection = null;
    selectRequest = select ? { name: select } : null;
    if (archive && root) reveal(root, archive.id, path, ci);
  }

  const navigate = (path: string, select: string | null = null) => go(path, select, true);

  function back() {
    const p = history?.back();
    historyVersion++;
    if (p) go(p.dir, p.select, false);
  }

  function forward() {
    const p = history?.forward();
    historyVersion++;
    if (p) go(p.dir, p.select, false);
  }

  async function onselect(entry: Entry | null) {
    const seq = ++selectSeq;
    history?.select(entry?.name ?? null);
    if (!entry || !archive) {
      selection = null;
      return;
    }
    const path = join(dir, entry.name);
    // Known at once from the row, so that a key pressed right after the click (Space,
    // copy path) acts on this entry; the rest comes with `stat`.
    selection = {
      info: { kind: entry.kind, path, len: entry.len, offset: null, crc32c: null, preview: null, encoding: null },
    };
    if (entry.kind === 'dir') return;
    try {
      const info = await api.stat(archive.id, path);
      if (seq === selectSeq) selection = { info };
    } catch (e) {
      if (seq === selectSeq) showError(toAppError(e));
    }
  }

  async function jump(typed: string): Promise<JumpResult> {
    if (!archive) return 'error';
    try {
      // `info.path` is the stored spelling, whatever case was typed.
      const info = await api.stat(archive.id, normalizeInput(typed));
      if (info.kind === 'dir') navigate(info.path);
      else {
        navigate(parent(info.path), basename(info.path));
        selection = { info };
      }
      fileList?.focus();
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
    if (!archive || selection?.info.kind !== 'file') return;
    try {
      const dest = await api.saveFile(archive.id, selection.info.path);
      if (dest) banner = { tone: 'info', text: t.saved(dest) };
    } catch (e) {
      showError(toAppError(e), t.saveAs);
    }
  }

  /** The path "copy" acts on: the selection, else the directory shown. */
  const target = () => selection?.info.path ?? dir;

  // Called straight from the key or click handler: the clipboard write needs the gesture.
  function copy(kind: 'path' | 'gdal') {
    if (!archive) return;
    const p = target();
    let text: string;
    if (kind === 'path') text = p;
    else {
      const prefix = archive.info.gdalPrefix;
      if (!prefix) {
        showToast(t.gdalUnavailable);
        return;
      }
      text = p === '' ? prefix : `${prefix}/${p}`;
    }
    copyText(text).then((ok) => showToast(ok ? t.copied(text) : t.copyFailed));
  }

  function contextMenu(entry: Entry, x: number, y: number) {
    const items: MenuItem[] = [
      { label: t.copyPath, shortcut: t.keys.copyPath, testid: 'menu-copy-path', action: () => copy('path') },
      {
        label: t.copyGdalPath,
        shortcut: t.keys.copyGdal,
        testid: 'menu-copy-gdal',
        disabled: !archive?.info.gdalPrefix,
        action: () => copy('gdal'),
      },
      'separator',
    ];
    if (entry.kind === 'file') {
      items.push({ label: t.quickLook, shortcut: t.keys.quickLook, testid: 'menu-quicklook', action: openQuickLook });
      items.push({ label: t.saveAs, testid: 'menu-save', action: save });
    } else {
      items.push({ label: t.openFolder, testid: 'menu-open', action: () => navigate(join(dir, entry.name)) });
    }
    menu = { x, y, items };
  }

  function openQuickLook() {
    if (selection?.info.kind === 'file') quickLook = true;
  }

  function closeQuickLook() {
    quickLook = false;
    fileList?.focus();
  }

  // Layout.
  function setLayout(next: typeof layout) {
    layout = next;
    saveLayout(next);
  }
  /** The layout when a drag began: a pane collapsed by that drag keeps its size from
   *  before it, not the last size the pointer passed through on the way to the edge. */
  let dragBase: typeof layout | null = null;
  const resize = (id: SplitterId) => (raw: number) => setLayout(applyDrag(dragBase ?? layout, id, raw, fitted));
  const reset = (id: SplitterId) => () => setLayout(resetSplitter(layout, id));
  const toggle = (id: SplitterId) => () => setLayout(toggleSplitter(layout, id));
  const togglePreview = () => setLayout({ ...layout, previewHidden: !layout.previewHidden });
  const toggleDetails = () => setLayout({ ...layout, detailsHidden: !layout.detailsHidden });
  const paneToggles = $derived([
    { which: 'tree', name: t.paneTree, keys: t.keys.tree, shown: !layout.treeHidden, act: toggle('tree') },
    { which: 'preview', name: t.panePreview, keys: t.keys.preview, shown: !layout.previewHidden, act: togglePreview },
    { which: 'details', name: t.paneDetails, keys: t.keys.details, shown: !layout.detailsHidden, act: toggleDetails },
  ]);

  function onWindowKey(ev: KeyboardEvent) {
    if (!archive || quickLook || menu) return;
    const cmd = ev.metaKey && !ev.ctrlKey;
    // Letters by physical key: with ⌥ held, `key` is a composed character on macOS.
    const code = ev.code;
    let handled = true;
    if (cmd && !ev.shiftKey && !ev.altKey && code === 'KeyL') pathBar?.edit();
    else if (cmd && !ev.shiftKey && !ev.altKey && code === 'BracketLeft') back();
    else if (cmd && !ev.shiftKey && !ev.altKey && code === 'BracketRight') forward();
    else if (ev.metaKey && ev.ctrlKey && !ev.altKey && !ev.shiftKey && code === 'KeyS') toggle('tree')();
    else if (cmd && ev.shiftKey && !ev.altKey && code === 'KeyP') togglePreview();
    else if (cmd && ev.altKey && !ev.shiftKey && code === 'KeyI') toggleDetails();
    else if (cmd && ev.altKey && !ev.shiftKey && code === 'KeyC') copy('path');
    else if (cmd && ev.altKey && ev.shiftKey && code === 'KeyC') copy('gdal');
    else handled = false;
    if (handled) ev.preventDefault();
  }

  // Mouse back/forward buttons (where the platform reports them as buttons 3 and 4).
  function onMouseUp(ev: MouseEvent) {
    if (!archive || quickLook) return;
    if (ev.button === 3) {
      ev.preventDefault();
      back();
    } else if (ev.button === 4) {
      ev.preventDefault();
      forward();
    }
  }

  // Remember where the user is, for the next launch.
  $effect(() => {
    if (!archive) return;
    saveSession({
      path: archive.info.path,
      fingerprint: archive.info.fingerprint,
      dir,
      select: selection ? basename(selection.info.path) : (selectRequest?.name ?? null),
    });
  });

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
    (async () => {
      const s = await loadSettings();
      layout = s.layout;
      const p = await api.startupPath().catch(() => null);
      if (p) return openPath(p);
      const last = s.session;
      if (!last) return;
      // Reopen the last archive only if it is still the same file (fingerprint).
      try {
        const opened = await api.openArchive(last.path, last.fingerprint);
        await openWith(Promise.resolve(opened), { dir: last.dir, select: last.select });
      } catch {
        saveSession(null);
        banner = { tone: 'warn', text: t.restoreFailed(basename(last.path.replaceAll('\\', '/'))) };
      }
    })();
    const flush = () => flushSettings();
    window.addEventListener('pagehide', flush);
    return () => {
      unlisten?.();
      window.removeEventListener('pagehide', flush);
    };
  });
</script>

<svelte:window onkeydown={onWindowKey} onmouseup={onMouseUp} />

<div class="app">
  <header class="toolbar">
    <button class="btn" onclick={pick} disabled={busy} data-testid="toolbar-open">{t.open}</button>
    {#if archive}
      <PathBar
        bind:this={pathBar}
        rootName={archiveName}
        {dir}
        editValue={selection?.info.path ?? dir}
        {canBack}
        {canForward}
        onback={back}
        onforward={forward}
        onup={up}
        onnavigate={(p) => navigate(p)}
        onjump={jump}
      />
      {#if ci}
        <span class="badge" title={t.caseInsensitiveHint} data-testid="ci-badge">Aa</span>
      {/if}
      <div class="toggles" role="group">
        {#each paneToggles as { which, name, keys, shown, act } (which)}
          <button
            class="btn quiet icon"
            class:on={shown}
            aria-pressed={shown}
            aria-label={t.togglePane(name, shown, keys)}
            title={t.togglePane(name, shown, keys)}
            data-testid="toggle-{which}"
            onclick={act}
          >
            <svg viewBox="0 0 16 16" aria-hidden="true">
              <rect x="1.5" y="2.5" width="13" height="11" rx="2" />
              {#if which === 'tree'}
                <path d="M5.5 2.5v11" /><rect class="fill" x="2" y="3" width="3.5" height="10" rx="1" />
              {:else if which === 'preview'}
                <path d="M1.5 9h13" /><rect class="fill" x="2" y="9" width="12" height="4" rx="1" />
              {:else}
                <path d="M10.5 9v4.5M1.5 9h13" /><rect class="fill" x="10.5" y="9" width="3.5" height="4" rx="1" />
              {/if}
            </svg>
          </button>
        {/each}
      </div>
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
    <div
      class="main"
      bind:clientWidth={mainWidth}
      bind:clientHeight={mainHeight}
      style:--tree-w="{fitted.tree}px"
      style:--bottom-h="{fitted.bottom}px"
      style:--details-w="{fitted.details}px"
    >
      <aside class="side" id="pane-tree" hidden={fitted.tree === 0} data-testid="pane-tree">
        <div class="tree-scroll">
          <Tree {root} id={archive.id} current={dir} caseInsensitive={ci} onnavigate={(p) => navigate(p)} />
        </div>
        <section class="info" aria-label={t.archive} data-testid="archive-info">
          <button
            class="info-head"
            aria-expanded={layout.infoOpen}
            aria-controls="archive-info-body"
            onclick={() => setLayout({ ...layout, infoOpen: !layout.infoOpen })}
            data-testid="info-toggle"
          >
            <svg class="chev" class:open={layout.infoOpen} viewBox="0 0 10 10" aria-hidden="true"><path d="M3.5 2l3 3-3 3" /></svg>
            <h2>{t.archive}</h2>
            {#if !layout.infoOpen}<span class="faint summary num">{int(archive.info.fileCount)} · {size(archive.info.archiveLength)}</span>{/if}
          </button>
          {#if layout.infoOpen}
            <dl id="archive-info-body">
              <dt>{t.archiveFile}</dt>
              <dd class="selectable path" title={archive.info.path}>{archiveName}</dd>
              <dt>{t.archiveFiles}</dt>
              <dd class="num">{int(archive.info.fileCount)}</dd>
              <dt>{t.archiveSize}</dt>
              <dd class="num">{size(archive.info.archiveLength)}</dd>
              <dt>{t.archiveIndex}</dt>
              <dd class="num" data-testid="index-size">{size(archive.info.indexBytes)}</dd>
              <dt>{t.archiveBlocks}</dt>
              <dd class="num">{int(archive.info.blockCount)}</dd>
              <dt>{t.archiveRoot}</dt>
              <dd class="num">{t.archiveRootValue(int(archive.info.rootOffset), size(archive.info.rootLength))}</dd>
              <dt>{t.archiveCase}</dt>
              <dd>{ci ? t.archiveCaseInsensitive : t.archiveCaseSensitive}</dd>
            </dl>
          {/if}
        </section>
      </aside>
      <Splitter
        orientation="vertical"
        size={shownSize('tree', fitted)}
        min={MIN.tree}
        max={fitted.maxTree}
        sign={1}
        label={t.resizeTree}
        controls="pane-tree"
        testid="splitter-tree"
        onresize={resize('tree')}
        onstart={() => (dragBase = layout)}
        onend={() => (dragBase = null)}
        onreset={reset('tree')}
        ontoggle={toggle('tree')}
      />

      <section class="content">
        <div class="list-pane">
          <FileList
            bind:this={fileList}
            id={archive.id}
            {dir}
            sort={prefs.sort}
            {selectRequest}
            {onselect}
            onopendir={(e) => navigate(join(dir, e.name))}
            onup={up}
            onsort={(s) => {
              prefs.sort = s;
            }}
            oncontext={contextMenu}
            onquicklook={openQuickLook}
          />
        </div>
        <Splitter
          orientation="horizontal"
          size={shownSize('bottom', fitted)}
          min={MIN.preview}
          max={fitted.maxBottom}
          sign={-1}
          label={t.resizePreview}
          controls="pane-bottom"
          testid="splitter-bottom"
          onresize={resize('bottom')}
          onstart={() => (dragBase = layout)}
          onend={() => (dragBase = null)}
          onreset={reset('bottom')}
          ontoggle={toggle('bottom')}
        />
        <div class="bottom" id="pane-bottom" hidden={fitted.bottom === 0}>
          <div class="preview-pane" id="pane-preview" hidden={fitted.preview === 0} data-testid="pane-preview">
            {#if selection && selection.info.kind === 'file'}
              <Preview id={archive.id} info={selection.info} ondims={(d) => (dims = d)} />
            {:else if selection}
              <div class="empty">
                <span class="muted">{t.dirSelected}</span>
                <span class="mono selectable">{selection.info.path}</span>
              </div>
            {:else}
              <div class="empty faint">{t.noSelection}</div>
            {/if}
          </div>
          {#if fitted.preview > 0}
            <Splitter
              orientation="vertical"
              size={shownSize('details', fitted)}
              min={MIN.details}
              max={fitted.maxDetails}
              sign={-1}
              label={t.resizeDetails}
              controls="pane-details"
              testid="splitter-details"
              onresize={resize('details')}
              onstart={() => (dragBase = layout)}
              onend={() => (dragBase = null)}
              onreset={reset('details')}
              ontoggle={toggle('details')}
            />
          {/if}
          <div
            class="details-pane"
            class:wide={fitted.preview === 0}
            id="pane-details"
            hidden={fitted.details === 0}
            data-testid="pane-details"
          >
            <Details info={selection?.info ?? null} {dims} onsave={save} />
          </div>
        </div>
      </section>
    </div>
  {:else}
    <Welcome {recent} {busy} onpick={pick} onopen={openPath} />
  {/if}

  {#if dragOver}
    <div class="drop" aria-hidden="true"><span>{t.dropHere}</span></div>
  {/if}

  {#if toast}
    <div class="toast" role="status" data-testid="toast">{toast}</div>
  {/if}
</div>

{#if quickLook && archive && selection?.info.kind === 'file'}
  <QuickLook
    id={archive.id}
    info={selection.info}
    onclose={closeQuickLook}
    onstep={(d) => {
      fileList?.stepFile(d);
    }}
  />
{/if}

{#if menu}
  <Menu
    x={menu.x}
    y={menu.y}
    label={t.copyPath}
    items={menu.items}
    onclose={(restore) => {
      menu = null;
      if (restore) fileList?.focus();
    }}
  />
{/if}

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
    padding: 2px 7px;
    border-radius: 10px;
    border: 1px solid var(--border-strong);
    color: var(--text-2);
    background: var(--surface);
    cursor: help;
  }
  .toggles {
    display: flex;
    gap: 2px;
    flex: none;
  }
  .icon {
    width: 30px;
    padding: 0;
    justify-content: center;
    color: var(--text-3);
  }
  .icon.on {
    color: var(--text);
  }
  .icon svg {
    width: 16px;
    height: 16px;
  }
  .icon rect,
  .icon path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.2;
  }
  .icon .fill {
    fill: currentColor;
    stroke: none;
    opacity: 0;
  }
  .icon.on .fill {
    opacity: 0.35;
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
    display: flex;
    overflow: hidden;
  }
  .side {
    flex: none;
    width: var(--tree-w);
    display: flex;
    flex-direction: column;
    min-height: 0;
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
    font-size: 12px;
  }
  .info-head {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    padding: 0 12px 0 10px;
    border: 0;
    background: none;
    text-align: left;
  }
  .info-head:hover {
    background: var(--hover);
  }
  .info-head h2 {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
  }
  .summary {
    margin-left: auto;
    font-size: 11px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .chev {
    width: 10px;
    height: 10px;
    flex: none;
    color: var(--text-3);
    transition: transform 0.12s ease;
  }
  .chev.open {
    transform: rotate(90deg);
  }
  .chev path {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.4;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .info dl {
    margin: 0;
    padding: 0 14px 12px 26px;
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
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    min-height: 0;
  }
  .list-pane {
    flex: 1;
    min-height: 0;
  }
  .bottom {
    flex: none;
    height: var(--bottom-h);
    display: flex;
    min-height: 0;
  }
  .preview-pane {
    flex: 1;
    min-width: 0;
    min-height: 0;
    background: var(--surface);
  }
  .details-pane {
    flex: none;
    width: var(--details-w);
    min-height: 0;
  }
  .details-pane.wide {
    flex: 1;
    width: auto;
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
  .toast {
    position: absolute;
    left: 50%;
    bottom: 36px;
    transform: translateX(-50%);
    max-width: min(640px, calc(100% - 32px));
    padding: 6px 14px;
    border-radius: 8px;
    background: color-mix(in srgb, var(--text) 88%, transparent);
    color: var(--bg);
    font-size: 12px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    pointer-events: none;
    z-index: 30;
  }
</style>
