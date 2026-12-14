// Settings persisted by the backend (src-tauri/src/settings.rs). Changes are written
// after a short pause, so dragging a splitter or scrolling through a list does not turn
// into a file write per frame or per row.
import { api, type LayoutSettings, type Session, type Settings } from './api';
import { DEFAULT_LAYOUT, sanitizeLayout } from './layout';

export const SAVE_DELAY_MS = 400;

let current: Settings = { layout: { ...DEFAULT_LAYOUT }, session: null };
let timer: ReturnType<typeof setTimeout> | null = null;

export async function loadSettings(): Promise<Settings> {
  try {
    const s = await api.settingsLoad();
    current = { layout: sanitizeLayout(s?.layout), session: s?.session ?? null };
  } catch {
    // Defaults; the app works without stored settings.
  }
  return current;
}

function schedule(): void {
  if (timer) clearTimeout(timer);
  timer = setTimeout(flushSettings, SAVE_DELAY_MS);
}

export function flushSettings(): void {
  if (timer) clearTimeout(timer);
  timer = null;
  api.settingsSave(current).catch(() => {});
}

export function saveLayout(layout: LayoutSettings): void {
  current = { ...current, layout: { ...layout } };
  schedule();
}

export function saveSession(session: Session | null): void {
  const same = JSON.stringify(session) === JSON.stringify(current.session);
  if (same) return;
  current = { ...current, session: session ? { ...session } : null };
  schedule();
}
