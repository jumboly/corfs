// Choices that last for this run of the app only (not saved): the text encoding the user
// picked applies to every text preview until set back to automatic.
import type { Sort, TextEncoding } from './api';

export const prefs = $state<{ encoding: 'auto' | TextEncoding; sort: Sort }>({
  encoding: 'auto',
  sort: { key: 'name', desc: false },
});
