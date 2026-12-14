// The one place the UI talks to the backend. Components import `api` and the types
// from here only; the implementation (`$backend`) is the Tauri IPC in the app and an
// in-memory fake archive in browser tests (chosen at build time, see vite.config.ts).
import { backend } from '$backend';

export type ArchiveId = number;

export interface ArchiveInfo {
  /** The file path, or the URL of a remote archive (without a fragment). */
  path: string;
  /** Opened by URL: browsing works; verify, extract and search do not. */
  remote: boolean;
  /** Verify, extract and search are available: a single local archive (not remote, not a collection). */
  scannable: boolean;
  /**
   * The manifest's row count when a CORFS collection is open (several archives read as one); null for a single
   * archive. The header facts below are null for a collection (counting them would open every archive).
   */
  collectionRows: number | null;
  fileCount: number | null;
  archiveLength: number | null;
  blockCount: number | null;
  caseInsensitive: boolean;
  rootOffset: number | null;
  rootLength: number | null;
  /** Root table plus every index block. */
  indexBytes: number | null;
  /** Identity of the file when opened; given back to `openArchive` to reopen only the same file. */
  fingerprint: string;
  /** `/vsicorfs/<archive>`; null when no GDAL path can name this file. */
  gdalPrefix: string | null;
}

export interface OpenedArchive {
  id: ArchiveId;
  info: ArchiveInfo;
}

/** Where a page ended; opaque, handed back to get the next page. */
export interface Cursor {
  name: string;
  dir: boolean;
}

export type EntryKind = 'file' | 'dir';

export interface Entry {
  name: string;
  kind: EntryKind;
  /** null for directories */
  len: number | null;
}

/** A page in key order (folders first). */
export interface Page {
  entries: Entry[];
  next: Cursor | null;
}

export type SortKey = 'name' | 'kind' | 'size';

export interface Sort {
  key: SortKey;
  desc: boolean;
}

/** A page of a sorted directory (at most SORT_LIMIT entries). */
export interface SortedPage {
  entries: Entry[];
  total: number;
  /** The first `dirs` entries are folders, in every order. */
  dirs: number;
}

/** Where `locate` found an entry: an index in a sorted directory, or a page that
 *  starts at it in a key-order directory. */
export interface Located {
  index: number | null;
  page: Page | null;
}

export type PreviewKind = 'image' | 'text' | 'binary';
export type TextEncoding = 'utf-8' | 'shift_jis' | 'euc-jp';

export interface FileInfo {
  kind: EntryKind;
  /** As stored in the archive. */
  path: string;
  len: number | null;
  offset: number | null;
  crc32c: number | null;
  preview: PreviewKind | null;
  /** The encoding a text preview starts with (never EUC-JP; that is chosen by hand). */
  encoding: TextEncoding | null;
}

export interface Recent {
  path: string;
  exists: boolean;
}

export interface LayoutSettings {
  treeWidth: number;
  previewHeight: number;
  detailsWidth: number;
  treeHidden: boolean;
  previewHidden: boolean;
  detailsHidden: boolean;
  infoOpen: boolean;
}

export interface Session {
  path: string;
  fingerprint: string;
  dir: string;
  select: string | null;
}

export interface Settings {
  layout: LayoutSettings;
  session: Session | null;
}

export type ErrorKind =
  | 'not_found'
  | 'not_a_directory'
  | 'not_a_file'
  | 'invalid_path'
  | 'corrupt'
  | 'changed'
  | 'unknown_archive'
  | 'cancelled'
  | 'busy'
  | 'exists'
  | 'invalid_url'
  | 'not_for_remote'
  | 'http_not_found'
  | 'http_denied'
  | 'http_no_range'
  | 'http_timeout'
  | 'http_unreachable'
  | 'http'
  | 'io'
  | 'internal';

/** Requests made and bytes received for a remote archive since it was opened. */
export interface RemoteStats {
  requests: number;
  bytes: number;
}

// ---- Stage 2b: background tasks (src-tauri/src/tasks.rs). ----

export type TaskKind = 'pack' | 'verify' | 'extract' | 'search';
export type TaskId = number;

export interface TaskProgress {
  /** Files done; for a search, entries scanned. */
  files: number;
  bytes: number;
  /** Known for packing and for verifying / extracting a whole archive. */
  totalFiles: number | null;
  path: string;
}

export interface SearchHit {
  /** Full archive path as stored. */
  path: string;
  kind: EntryKind;
  len: number | null;
}

export type Outcome = 'ok' | 'cancelled' | 'failed';
export type CleanupKind = 'removed' | 'kept_preexisting' | 'kept_changed' | 'remove_failed' | 'nothing';

export interface PackResult {
  path: string;
  files: number;
  dirs: number;
  dataBytes: number;
  dedupedFiles: number;
  dedupedBytes: number;
  indexBytes: number;
  archiveBytes: number;
}

/** What an extract did about its output, whatever the outcome. */
export interface ExtractNote {
  out: string;
  cleanup?: CleanupKind;
  detail?: string;
}

export interface TaskEnd {
  outcome: Outcome;
  /** pack: PackResult; verify: { files }; extract: { files, out }; search: { hits, more, scanned }. */
  result: Record<string, unknown> | null;
  error: AppError | null;
  note: Record<string, unknown> | null;
}

export interface TaskEvent {
  id: TaskId;
  kind: TaskKind;
  archive: ArchiveId | null;
  progress: TaskProgress;
  elapsedMs: number;
  /** Search results since the previous event. */
  hits: SearchHit[];
  /** Only on the last event of a task. */
  end: TaskEnd | null;
}

/** A path chosen in a native dialog, held by the backend; the UI only shows `path`. */
export interface Picked {
  token: string;
  path: string;
  name: string;
}

export type DedupChoice = 'none' | 'directory' | 'archive';

export interface PackOptions {
  dedup: DedupChoice;
  caseInsensitive: boolean;
}

/** Results shown at most (src-tauri/src/search.rs CAP). */
export const SEARCH_CAP = 10_000;

export interface AppError {
  kind: ErrorKind;
  message: string;
}

/** Most entries one listing call returns (the backend caps it too). */
export const MAX_PAGE = 1000;

/** Directories up to this many entries are sorted (src-tauri/src/sorted.rs SORT_LIMIT). */
export const SORT_LIMIT = 100_000;

export interface Api {
  startupPath(): Promise<string | null>;
  recentList(): Promise<Recent[]>;
  /** With `expect`, refuses (kind 'changed') a file that is not the one fingerprinted. */
  openArchive(path: string, expect?: string): Promise<OpenedArchive>;
  /** Native open dialog; null when cancelled. */
  pickArchive(): Promise<OpenedArchive | null>;
  /** An http:// or https:// URL; anything else rejects with 'invalid_url'. */
  openUrl(url: string): Promise<OpenedArchive>;
  /** Counters of a remote archive; null for a local one. */
  remoteStats(id: ArchiveId): Promise<RemoteStats | null>;
  closeArchive(id: ArchiveId): Promise<void>;
  /** Rejects with kind 'changed' once the file on disk changed (and closes it). */
  checkArchive(id: ArchiveId): Promise<void>;
  /** Key order, folders first; `dirsOnly` reads no files (the tree). */
  listDir(id: ArchiveId, dir: string, after: Cursor | null, limit: number, dirsOnly: boolean): Promise<Page>;
  /** null when the directory is too big to sort. */
  listSorted(id: ArchiveId, dir: string, sort: Sort, offset: number, limit: number): Promise<SortedPage | null>;
  /** First entry starting with `query` (or named `query` when `exact`); `sort` null = key order. */
  locate(
    id: ArchiveId,
    dir: string,
    sort: Sort | null,
    query: string,
    exact: boolean,
    limit: number,
  ): Promise<Located | null>;
  stat(id: ArchiveId, path: string): Promise<FileInfo>;
  /** Native save dialog, then copy; the saved path, or null when cancelled. */
  saveFile(id: ArchiveId, path: string): Promise<string | null>;
  /** URL for `<img src>`. */
  fileUrl(id: ArchiveId, path: string): string;
  /** The first `n` bytes of a file (fewer if it is shorter), by a Range request. */
  readHead(id: ArchiveId, path: string, n: number): Promise<Uint8Array>;
  /** Paths dropped onto the window. Returns an unsubscribe function. */
  onDrop(handler: (paths: string[]) => void, hover: (over: boolean) => void): Promise<() => void>;
  settingsLoad(): Promise<Settings>;
  settingsSave(settings: Settings): Promise<void>;

  /** Native folder picker; null when cancelled. */
  pickFolder(role: 'pack_source' | 'extract_parent'): Promise<Picked | null>;
  /** Native save dialog for a new archive (`name` suggested); null when cancelled. */
  pickPackDest(name: string): Promise<Picked | null>;
  /** A pack source for a folder that was just dropped onto the window; null otherwise. */
  claimDroppedFolder(path: string): Promise<Picked | null>;
  /** Rejects with 'exists' when the destination is there, 'busy' while a pack runs. */
  startPack(source: string, dest: string, options: PackOptions): Promise<TaskId>;
  startVerify(id: ArchiveId): Promise<TaskId>;
  /** Into `parent/name`, or `parent` itself when `name` is ''. `dir` '' = the whole archive. */
  startExtract(id: ArchiveId, dir: string, parent: string, name: string): Promise<TaskId>;
  /** Cancels the running search, if any. */
  startSearch(id: ArchiveId, scope: string, pattern: string): Promise<TaskId>;
  /** False when the task already ended. */
  cancelTask(task: TaskId): Promise<boolean>;
  /** Progress and results of every task. Returns an unsubscribe function. */
  onTask(handler: (e: TaskEvent) => void): Promise<() => void>;
}

export const api: Api = backend;

export function toAppError(e: unknown): AppError {
  if (e && typeof e === 'object' && 'kind' in e && 'message' in e) {
    return { kind: String(e.kind) as ErrorKind, message: String(e.message) };
  }
  return { kind: 'internal', message: e instanceof Error ? e.message : String(e) };
}
