// Type-to-select in the list: characters typed in quick succession form one prefix;
// a pause starts a new one (as in Finder).

export const TYPEAHEAD_RESET_MS = 1000;

export class TypeAhead {
  private buffer = '';
  private last = -Infinity;

  constructor(private readonly resetMs = TYPEAHEAD_RESET_MS) {}

  /** Adds `ch` typed at `now` (ms) and returns the prefix to look for. */
  type(ch: string, now: number): string {
    if (now - this.last > this.resetMs) this.buffer = '';
    this.last = now;
    this.buffer += ch;
    return this.buffer;
  }

  /** Whether a prefix is being typed: Space then belongs to it instead of Quick Look. */
  active(now: number): boolean {
    return this.buffer !== '' && now - this.last <= this.resetMs;
  }

  reset(): void {
    this.buffer = '';
    this.last = -Infinity;
  }
}

/** Whether a key event is a character to type (not a shortcut or a named key). */
export function isTypeable(ev: { key: string; metaKey: boolean; ctrlKey: boolean; altKey: boolean }): boolean {
  return ev.key.length > 0 && [...ev.key].length === 1 && !ev.metaKey && !ev.ctrlKey && !ev.altKey;
}
