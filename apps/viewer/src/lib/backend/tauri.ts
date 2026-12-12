// The real backend: Tauri commands plus the `corfs:` URI scheme for file bytes.
import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import type { Api, ArchiveId } from '../api';

// `convertFileSrc` percent-encodes the whole string (including '/') and picks the URL
// form the platform needs (`corfs://localhost/…` or `http://corfs.localhost/…`).
function url(id: ArchiveId, path: string): string {
  return convertFileSrc(`${id}/${path}`, 'corfs');
}

export const backend: Api = {
  startupPath: () => invoke('startup_path'),
  recentList: () => invoke('recent_list'),
  openArchive: (path, expect) => invoke('open_archive', { path, expect: expect ?? null }),
  pickArchive: () => invoke('pick_archive'),
  closeArchive: (id) => invoke('close_archive', { id }),
  checkArchive: (id) => invoke('check_archive', { id }),
  listDir: (id, dir, after, limit, dirsOnly) => invoke('list_dir', { id, dir, after, limit, dirsOnly }),
  listSorted: (id, dir, sort, offset, limit) => invoke('list_sorted', { id, dir, sort, offset, limit }),
  locate: (id, dir, sort, query, exact, limit) => invoke('locate', { id, dir, sort, query, exact, limit }),
  stat: (id, path) => invoke('stat', { id, path }),
  saveFile: (id, path) => invoke('save_file', { id, path }),
  fileUrl: url,
  async readHead(id, path, n) {
    if (n <= 0) return new Uint8Array();
    // Bytes, not text: the preview decodes them itself in the encoding the user picks.
    const r = await fetch(url(id, path), { headers: { Range: `bytes=0-${n - 1}` } });
    if (!r.ok) throw { kind: r.status === 404 ? 'not_found' : 'io', message: `HTTP ${r.status}` };
    // A 200 (zero-length file, or a server that ignored the Range) may be longer.
    return new Uint8Array(await r.arrayBuffer()).slice(0, n);
  },
  async onDrop(handler, hover) {
    return getCurrentWebview().onDragDropEvent((e) => {
      const p = e.payload;
      if (p.type === 'over' || p.type === 'enter') hover(true);
      else if (p.type === 'leave') hover(false);
      else if (p.type === 'drop') {
        hover(false);
        handler(p.paths);
      }
    });
  },
  settingsLoad: () => invoke('settings_load'),
  settingsSave: (settings) => invoke('settings_save', { settings }),
};
