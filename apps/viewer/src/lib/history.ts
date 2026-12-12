// Back/forward history of one archive. Each entry is a directory plus the item that was
// selected in it when the user left, so going back lands on the same row.

export interface Place {
  dir: string;
  select: string | null;
}

/** Entries kept; older ones are dropped (a long session must not grow without bound). */
export const MAX_HISTORY = 200;

export class History {
  private entries: Place[];
  private index = 0;

  constructor(start: Place) {
    this.entries = [{ ...start }];
  }

  get current(): Place {
    return this.entries[this.index];
  }

  get canBack(): boolean {
    return this.index > 0;
  }

  get canForward(): boolean {
    return this.index < this.entries.length - 1;
  }

  /** Remembers the selection in the current place (called whenever it changes). */
  select(name: string | null): void {
    this.entries[this.index] = { ...this.current, select: name };
  }

  /** A new place; drops anything forward of the current one. Going to the directory
   *  already shown only updates its selection. */
  push(p: Place): void {
    if (p.dir === this.current.dir) {
      this.select(p.select);
      return;
    }
    this.entries.splice(this.index + 1);
    this.entries.push({ ...p });
    if (this.entries.length > MAX_HISTORY) this.entries.splice(0, this.entries.length - MAX_HISTORY);
    this.index = this.entries.length - 1;
  }

  back(): Place | null {
    if (!this.canBack) return null;
    this.index--;
    return this.current;
  }

  forward(): Place | null {
    if (!this.canForward) return null;
    this.index++;
    return this.current;
  }
}
