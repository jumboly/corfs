// The one place the UI talks to the backend. Components import `api` and the types
// from here only; the implementation (`$backend`) is the Tauri IPC in the app and an
// in-memory fake archive in browser tests (chosen at build time, see vite.config.ts).
import { backend } from '$backend';

export type ArchiveId = number;

export interface ArchiveInfo {
  path: string;
  fileCount: number;
  archiveLength: number;
  blockCount: number;
  caseInsensitive: boolean;
  rootOffset: number;
  rootLength: number;
  /** Root table plus every index block. */
  indexBytes: number;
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
  | 'io'
  | 'internal';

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
}

export const api: Api = backend;

export function toAppError(e: unknown): AppError {
  if (e && typeof e === 'object' && 'kind' in e && 'message' in e) {
    return { kind: String(e.kind) as ErrorKind, message: String(e.message) };
  }
  return { kind: 'internal', message: e instanceof Error ? e.message : String(e) };
}
