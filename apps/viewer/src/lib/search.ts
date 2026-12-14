// The search view's state: one search at a time, restarted (debounced) as the pattern
// changes, results streamed in from task events and capped for display. Plain
// TypeScript with injected backend and timers, so the state machine is unit-tested.
import { SEARCH_CAP, toAppError, type AppError, type SearchHit, type TaskEvent, type TaskId } from './api';

export const DEBOUNCE_MS = 250;

export interface SearchBackend {
  start(scope: string, pattern: string): Promise<TaskId>;
  cancel(id: TaskId): Promise<unknown>;
}

export interface Timers {
  set(fn: () => void, ms: number): unknown;
  clear(handle: unknown): void;
}

const realTimers: Timers = {
  set: (fn, ms) => setTimeout(fn, ms),
  clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

export class SearchSession {
  pattern = '';
  /** The folder searched ('' = the whole archive). */
  scope = '';
  hits: SearchHit[] = [];
  /** More matches exist than are shown (the backend stopped at the cap). */
  more = false;
  running = false;
  /** Stopped by the user before the end; the results so far stay. */
  stopped = false;
  error: AppError | null = null;
  scanned = 0;

  private current: TaskId | null = null;
  /** Bumped by every restart and close; a start that resolves under an old value is stale. */
  private seq = 0;
  /** Events that came while the start command was still in flight (the backend may
   *  report before the command returns the task's id). */
  private early: TaskEvent[] = [];
  private retired = new Set<TaskId>();
  private timer: unknown = null;

  constructor(
    private readonly backend: SearchBackend,
    private readonly onChange: () => void,
    private readonly timers: Timers = realTimers,
    private readonly cap = SEARCH_CAP,
  ) {}

  /** The pattern was edited: search again after a pause in typing. */
  type(pattern: string): void {
    this.pattern = pattern;
    this.clearTimer();
    if (pattern === '') {
      this.halt();
      this.reset();
      this.onChange();
      return;
    }
    this.timer = this.timers.set(() => {
      this.timer = null;
      void this.restart();
    }, DEBOUNCE_MS);
  }

  /** A new scope applies at once (a click, not typing). */
  setScope(scope: string): void {
    this.scope = scope;
    if (this.pattern !== '') void this.restart();
  }

  /** Cancels the running search (if any) and starts one for the current pattern/scope. */
  async restart(): Promise<void> {
    this.clearTimer();
    this.halt();
    this.reset();
    if (this.pattern === '') {
      this.onChange();
      return;
    }
    this.running = true;
    this.onChange();
    const seq = ++this.seq;
    try {
      const id = await this.backend.start(this.scope, this.pattern);
      if (seq !== this.seq) {
        this.retire(id);
        return;
      }
      this.current = id;
      const early = this.early;
      this.early = [];
      for (const e of early) {
        if (e.id === id) this.apply(e);
        else this.retired.add(e.id);
      }
    } catch (e) {
      if (seq !== this.seq) return;
      this.running = false;
      this.error = toAppError(e);
      this.onChange();
    }
  }

  /** Every task event goes through here; only the current search's are used. */
  onEvent(ev: TaskEvent): void {
    if (ev.kind !== 'search' || this.retired.has(ev.id)) return;
    if (this.current === null) {
      if (this.running) this.early.push(ev);
      return;
    }
    if (ev.id === this.current) this.apply(ev);
  }

  /** The stop button: the results so far stay. */
  stop(): void {
    this.clearTimer();
    if (this.current !== null) void this.backend.cancel(this.current).catch(() => {});
  }

  /** Leaving the search view. */
  close(): void {
    this.clearTimer();
    this.halt();
    this.reset();
    this.pattern = '';
    this.onChange();
  }

  private apply(ev: TaskEvent): void {
    for (const h of ev.hits) {
      if (this.hits.length < this.cap) this.hits.push(h);
      else this.more = true;
    }
    this.scanned = ev.progress.files;
    const end = ev.end;
    if (end) {
      this.running = false;
      this.retired.add(ev.id);
      this.current = null;
      if (end.outcome === 'ok') this.more ||= end.result?.more === true;
      else if (end.outcome === 'cancelled') this.stopped = true;
      else this.error = end.error;
    }
    this.onChange();
  }

  /** Cancels whatever runs or is being started; its later events are ignored. */
  private halt(): void {
    this.seq++;
    if (this.current !== null) {
      this.retire(this.current);
      this.current = null;
    }
    this.early = [];
    this.running = false;
  }

  private retire(id: TaskId): void {
    this.retired.add(id);
    void this.backend.cancel(id).catch(() => {});
  }

  private reset(): void {
    this.hits = [];
    this.more = false;
    this.stopped = false;
    this.error = null;
    this.scanned = 0;
  }

  private clearTimer(): void {
    if (this.timer !== null) this.timers.clear(this.timer);
    this.timer = null;
  }
}
