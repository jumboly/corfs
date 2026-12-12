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

export interface Page {
  entries: Entry[];
  next: Cursor | null;
}

export type PreviewKind = 'image' | 'text' | 'binary';

export interface FileInfo {
  kind: EntryKind;
  len: number | null;
  preview: PreviewKind | null;
}

export interface Recent {
  path: string;
  exists: boolean;
}

export type ErrorKind =
  | 'not_found'
  | 'not_a_directory'
  | 'not_a_file'
  | 'invalid_path'
  | 'corrupt'
  | 'changed'
  | 'unknown_archive'
  | 'io'
  | 'internal';

export interface AppError {
  kind: ErrorKind;
  message: string;
}

/** Most entries one `listDir` call returns (the backend caps it too). */
export const MAX_PAGE = 1000;

export interface Api {
  startupPath(): Promise<string | null>;
  recentList(): Promise<Recent[]>;
  openArchive(path: string): Promise<OpenedArchive>;
  /** Native open dialog; null when cancelled. */
  pickArchive(): Promise<OpenedArchive | null>;
  closeArchive(id: ArchiveId): Promise<void>;
  /** Rejects with kind 'changed' once the file on disk changed (and closes it). */
  checkArchive(id: ArchiveId): Promise<void>;
  listDir(id: ArchiveId, dir: string, after: Cursor | null, limit: number, dirsOnly: boolean): Promise<Page>;
  stat(id: ArchiveId, path: string): Promise<FileInfo>;
  /** Native save dialog, then copy; the saved path, or null when cancelled. */
  saveFile(id: ArchiveId, path: string): Promise<string | null>;
  /** URL for `<img src>`. */
  fileUrl(id: ArchiveId, path: string): string;
  /** The first `n` bytes of a file (fewer if it is shorter), by a Range request. */
  readHead(id: ArchiveId, path: string, n: number, asText: boolean): Promise<Uint8Array>;
  /** Paths dropped onto the window. Returns an unsubscribe function. */
  onDrop(handler: (paths: string[]) => void, hover: (over: boolean) => void): Promise<() => void>;
}

export const api: Api = backend;

export function toAppError(e: unknown): AppError {
  if (e && typeof e === 'object' && 'kind' in e && 'message' in e) {
    return { kind: String(e.kind) as ErrorKind, message: String(e.message) };
  }
  return { kind: 'internal', message: e instanceof Error ? e.message : String(e) };
}
