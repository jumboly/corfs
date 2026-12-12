// What the progress bar shows: one entry per pack / verify / extract task, built from
// the backend's task events. Plain functions (no DOM, no Svelte) so they are unit-tested.
// Search events are not handled here; they belong to the search view (lib/search.ts).
import type { CleanupKind, ExtractNote, PackResult, TaskEnd, TaskEvent, TaskId, TaskKind, TaskProgress } from './api';

export interface TaskView {
  id: TaskId;
  kind: Exclude<TaskKind, 'search'>;
  progress: TaskProgress;
  elapsedMs: number;
  end: TaskEnd | null;
  /** The dialog asked for this one (an extract's destination, for the details). */
  label?: string;
}

/**
 * Applies one event. Events of a task replace its numbers; an event for an unknown id
 * adds it (the first event may arrive before the command that started the task
 * returns). Once ended, a task ignores anything later. Finished tasks stay until
 * dismissed; at most one entry per kind is kept: a new task of a kind replaces the
 * finished line of the previous one.
 */
export function reduceTasks(tasks: TaskView[], ev: TaskEvent): TaskView[] {
  if (ev.kind === 'search') return tasks;
  const kind = ev.kind;
  const i = tasks.findIndex((t) => t.id === ev.id);
  if (i >= 0) {
    if (tasks[i].end) return tasks;
    const next = tasks.slice();
    next[i] = { ...tasks[i], progress: ev.progress, elapsedMs: ev.elapsedMs, end: ev.end };
    return next;
  }
  const view: TaskView = { id: ev.id, kind, progress: ev.progress, elapsedMs: ev.elapsedMs, end: ev.end };
  // A running task of the same kind cannot exist (the backend refuses a second one);
  // a finished one is replaced by the new task.
  return [...tasks.filter((t) => t.kind !== kind), view].sort((a, b) => order(a.kind) - order(b.kind));
}

const order = (k: TaskKind) => ['pack', 'verify', 'extract', 'search'].indexOf(k);

export function dismissTask(tasks: TaskView[], id: TaskId): TaskView[] {
  return tasks.filter((t) => t.id !== id || !t.end);
}

export const running = (t: TaskView) => t.end === null;

/** Share done, 0..1, when the total is known (determinate bar); null otherwise. */
export function fraction(p: TaskProgress): number | null {
  if (p.totalFiles === null || p.totalFiles <= 0) return null;
  return Math.max(0, Math.min(1, p.files / p.totalFiles));
}

/** Keeps both ends of a long path visible: `a/b/…/y/z.png`. Counts code points so a
 *  character is never cut in half. */
export function middleTruncate(s: string, max: number): string {
  const chars = [...s];
  if (chars.length <= max) return s;
  if (max <= 1) return '…';
  const keep = max - 1;
  const head = Math.ceil(keep / 2);
  const tail = keep - head;
  return chars.slice(0, head).join('') + '…' + (tail > 0 ? chars.slice(chars.length - tail).join('') : '');
}

/** Seconds with one decimal under a minute, then m:ss. */
export function formatElapsed(ms: number): string {
  const s = Math.max(0, ms) / 1000;
  if (s < 60) return s.toFixed(1);
  const m = Math.floor(s / 60);
  return `${m}:${String(Math.floor(s % 60)).padStart(2, '0')}`;
}

export function packResult(t: TaskView): PackResult | null {
  return t.kind === 'pack' && t.end?.outcome === 'ok' ? (t.end.result as unknown as PackResult) : null;
}

export function extractNote(t: TaskView): ExtractNote | null {
  const n = t.end?.note;
  if (t.kind !== 'extract' || !n || typeof n.out !== 'string') return null;
  return { out: n.out, cleanup: n.cleanup as CleanupKind | undefined, detail: n.detail as string | undefined };
}

/** Number field of a result, or 0. */
export function resultNumber(t: TaskView, key: string): number {
  const v = t.end?.result?.[key];
  return typeof v === 'number' ? v : 0;
}
