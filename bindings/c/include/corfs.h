/*
 * corfs.h — C ABI for reading CORFS archives (libcorfs_c / corfs_c.dll).
 *
 * Written by hand and kept in step with bindings/c/src/lib.rs; the tests compile a C
 * and a C++ program against this header and run them, so a mismatch fails the build.
 * C99 or later, C++ (any standard with <stdint.h>/<stddef.h>).
 *
 * CONVENTIONS
 *
 * Status codes. Every function that can fail returns a corfs_status. CORFS_OK is 0.
 *   The values below never change; new codes may be added without changing
 *   CORFS_ABI_VERSION, so treat an unknown non-zero value as a generic error.
 *
 * Last error. After a call that returns anything but CORFS_OK, corfs_last_error()
 *   describes the failure (UTF-8, NUL-terminated). The text is per thread and stays
 *   valid until the next corfs_* call on the same thread. A CORFS_NOT_FOUND for an
 *   entry inside an archive is a normal outcome and sets the text to "" (building a
 *   message would cost more than the lookup). Successful calls leave it unchanged.
 *
 * Strings in. Every string argument is a pointer and a byte length (no NUL needed;
 *   a NUL inside is rejected or never matches). The pointer may be NULL when the
 *   length is 0. Text must be UTF-8; anything else gives CORFS_INVALID_ARGUMENT.
 *   Paths inside an archive use '/' and no leading '/': "dir/file.txt"; "" is the
 *   root directory. A path that cannot exist in an archive ("a//b", "/a") is simply
 *   not found. Local file-system paths are UTF-8 on every OS; on Windows they are
 *   converted to UTF-16 for the OS, so any Unicode path works (not the ANSI code page).
 *
 * Strings out. A name returned by corfs_dir_next is a pointer and a byte length,
 *   also NUL-terminated for convenience, owned by the iterator (see there).
 *
 * Sizes. Offsets and lengths inside archives and files are uint64_t. Lengths of
 *   caller memory are size_t and must not exceed PTRDIFF_MAX.
 *
 * Handles. corfs_archive, corfs_file and corfs_dir are opaque. Each *_close accepts
 *   NULL and does nothing then. Using a handle after closing it, closing it twice,
 *   or closing it while another thread is still using it is undefined behaviour (it
 *   is not detected). A NULL handle passed to any other function gives
 *   CORFS_INVALID_ARGUMENT; so does a NULL output pointer that is required.
 *   File and directory handles keep the archive they came from alive: the archive
 *   handle may be closed before them, in any order.
 *
 * Threads. A corfs_archive may be used from any number of threads at once (every
 *   function taking `const corfs_archive *`). A corfs_file may too: corfs_file_size,
 *   corfs_file_read_at and corfs_file_data have no shared position. A corfs_dir is
 *   used by one thread at a time (it may move between threads). Only the *_close
 *   functions need exclusive access.
 *
 * Panics. An internal error of the library never unwinds into the caller: the call
 *   returns CORFS_INTERNAL_ERROR. The handles passed to it can still be closed.
 *
 * Mapped or unmapped. A local archive is opened in one of two ways, and the name of
 *   the function says which; the library never guesses from the path.
 *   corfs_archive_open_mapped memory-maps the file: fastest, and corfs_file_data gives
 *   zero-copy access. Use it on local disks. The archive file must not be modified or
 *   truncated while it is open (including by other processes); truncation can kill
 *   the process with SIGBUS. Replace an archive by writing a new file and switching.
 *   corfs_archive_open_unmapped reads with positioned reads (pread). Use it on network
 *   file systems (NFS, SMB, EFS, ...), where a failed read of a mapping kills the
 *   process but a positioned read returns an error.
 *
 * Collections. corfs_collection_open_* open a CORFS collection: several archives read
 *   as one through a manifest (spec/collection.md). They return an ordinary
 *   corfs_archive, and every other function works on it unchanged. A path is read
 *   from the one archive of the manifest row with the longest path covering it (on
 *   '/' boundaries); the paths of rows and their ancestors are directories; a path no
 *   row covers is not there. A listing is the owning archive's listing plus the names
 *   rows make (as directories), in the same order. Each archive is opened on its
 *   first use, the same way for all (mapped, unmapped or URL), and checked against
 *   its row (size, root CRC-32C, case mode): a missing or mismatched archive makes
 *   that call fail with CORFS_CORRUPT (never CORFS_NOT_FOUND), and the call is tried
 *   again on the next use. A collection of up to 128 distinct archives keeps each open
 *   once used; one of more keeps at most 128 open, closing the least recently used and
 *   opening (and checking) them again when used. A corfs_file
 *   keeps its own archive open, so corfs_file_data stays valid until the file is
 *   closed, whatever the collection closes. An invalid manifest fails the open with CORFS_CORRUPT; a
 *   manifest of another version with CORFS_UNSUPPORTED_VERSION. Paths the manifest
 *   answers by itself read no archive. Opened archives stay open until the handle is
 *   closed (unmapped, one file handle each).
 *
 * Linking. Only functions are exported (no data), so the same header serves the
 *   shared library and the static one, and no __declspec(dllimport) is needed. The
 *   calling convention is the platform's C convention (cdecl on 32-bit Windows).
 *
 * ABI VERSION. CORFS_ABI_VERSION changes only on an incompatible change: a function
 *   removed or its signature or meaning changed, a constant renumbered, a rule above
 *   weakened. Adding functions or constants does not change it. Check at load time
 *   that corfs_abi_version() == CORFS_ABI_VERSION. Version 1 is the ABI as first
 *   published; changes made before that publication did not raise it.
 */
#ifndef CORFS_H
#define CORFS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define CORFS_ABI_VERSION 1

typedef int32_t corfs_status;

#define CORFS_OK 0
/* No such entry (or archive file). For an entry, not an error: last error is "". */
#define CORFS_NOT_FOUND 1
/* NULL handle or output, non-UTF-8 text, a bad URL, an out-of-range constant. */
#define CORFS_INVALID_ARGUMENT 2
/* The operating system refused (permission, ...) or a read failed. */
#define CORFS_IO_ERROR 3
/* Not a CORFS archive, or a damaged one (bad magic, truncated, CRC mismatch). */
#define CORFS_CORRUPT 4
/* A CORFS archive of a format version or with flags this library does not read. */
#define CORFS_UNSUPPORTED_VERSION 5
/* A range request failed (network, HTTP status, server without Range, object changed). */
#define CORFS_REMOTE_ERROR 6
/* Not available here: URLs in a build without them, zero-copy access to a file of an
 * archive that is not memory-mapped. */
#define CORFS_UNSUPPORTED 7
/* A bug in the library (a caught panic). */
#define CORFS_INTERNAL_ERROR 8

/* What corfs_archive_info reports where a value is not known (a collection). */
#define CORFS_UNKNOWN UINT64_MAX

/* Entry kinds. */
#define CORFS_KIND_NONE 0 /* only from corfs_dir_next: the listing has ended */
#define CORFS_KIND_FILE 1
#define CORFS_KIND_DIR 2

/* What corfs_dir_open lists. */
#define CORFS_LIST_FILES 1
#define CORFS_LIST_DIRS 2
#define CORFS_LIST_ALL 3 /* files first, then subdirectories */

typedef struct corfs_archive corfs_archive;
typedef struct corfs_file corfs_file;
typedef struct corfs_dir corfs_dir;

/* CORFS_ABI_VERSION of the library actually loaded. */
uint32_t corfs_abi_version(void);

/* Text of the last failure on this thread (see CONVENTIONS). Never NULL. */
const char *corfs_last_error(void);

/* ---- Archives ---------------------------------------------------------------- */

/* Opens a local archive by memory-mapping it (see "Mapped or unmapped" above). Checks
 * the header, the file length and the root table; nothing that grows with the number
 * of files. A missing file gives CORFS_NOT_FOUND (with a message). */
corfs_status corfs_archive_open_mapped(const char *path, size_t path_len,
                                       corfs_archive **out);

/* Opens a local archive with positioned reads (pread) instead of a memory mapping
 * (see "Mapped or unmapped" above). Use it for archives on network file systems (NFS,
 * SMB, EFS, ...): there a failed read of a mapping kills the process (SIGBUS, or an
 * access violation on Windows), while a positioned read fails with CORFS_IO_ERROR. On
 * a local disk prefer corfs_archive_open_mapped, which is faster.
 * The archive is read like a remote one: one read (sometimes two) at open; each
 * lookup reads at most one index block (kept in a 64 MiB cache, CRC-checked on every
 * read); each corfs_file_read_at is one read, and partial reads are not checked
 * against the file's CRC; corfs_file_data gives CORFS_UNSUPPORTED. The file must not
 * be modified while it is open (truncation gives CORFS_IO_ERROR, other changes
 * CORFS_CORRUPT where a CRC is checked). A missing file gives CORFS_NOT_FOUND (with
 * a message). Available in every build. */
corfs_status corfs_archive_open_unmapped(const char *path, size_t path_len,
                                         corfs_archive **out);

/* Opens an archive over HTTP(S) Range requests: one request (sometimes two) at open;
 * later each lookup fetches at most one index block (kept in a 64 MiB cache) and
 * each corfs_file_read_at makes one request. CORFS_UNSUPPORTED in a library built
 * without URL support. */
corfs_status corfs_archive_open_url(const char *url, size_t url_len, corfs_archive **out);

/* Open a collection (see "Collections" above) from the manifest file at `path` (its
 * archive references are relative to its directory), reading each archive as
 * corfs_archive_open_mapped or corfs_archive_open_unmapped would; or from the manifest
 * at `url` (one request; each archive at the URL its reference resolves to, with the
 * manifest's query string). Only the manifest is read here. The unmapped and URL
 * kinds share one 64 MiB index-block cache among all archives, and fetch the first
 * 16 KiB of each archive to open it. corfs_file_data works for files of a mapped
 * collection. corfs_collection_open_url gives CORFS_UNSUPPORTED in a library built
 * without URL support. A missing manifest file gives CORFS_NOT_FOUND. */
corfs_status corfs_collection_open_mapped(const char *path, size_t path_len,
                                          corfs_archive **out);
corfs_status corfs_collection_open_unmapped(const char *path, size_t path_len,
                                            corfs_archive **out);
corfs_status corfs_collection_open_url(const char *url, size_t url_len, corfs_archive **out);

/* Closes an archive or a collection. */
void corfs_archive_close(corfs_archive *archive);

/* Basic facts from the header. Each output may be NULL if not wanted.
 * case_insensitive: 1 if paths are stored in ASCII lower case and looked up ignoring
 * ASCII case, else 0.
 * For a collection, file_count and archive_size are CORFS_UNKNOWN (counting would
 * open every archive) and case_insensitive is the manifest's. */
corfs_status corfs_archive_info(const corfs_archive *archive, uint64_t *file_count,
                                uint64_t *archive_size, int32_t *case_insensitive);

/* What `path` is: *kind = CORFS_KIND_FILE (and *size its length) or CORFS_KIND_DIR
 * (*size = 0). CORFS_NOT_FOUND if nothing is there. Outputs may be NULL. */
corfs_status corfs_stat(const corfs_archive *archive, const char *path, size_t path_len,
                        int32_t *kind, uint64_t *size);

/* ---- Files ------------------------------------------------------------------- */

/* Opens the file at `path`. CORFS_NOT_FOUND if there is no file there, also when it
 * is a directory (corfs_stat tells which). */
corfs_status corfs_file_open(const corfs_archive *archive, const char *path,
                             size_t path_len, corfs_file **out);

void corfs_file_close(corfs_file *file);

corfs_status corfs_file_size(const corfs_file *file, uint64_t *size);

/* Copies min(buf_len, size - offset) bytes at `offset` into `buf` and sets *n_read
 * to that count: always that many, never fewer, so 0 means offset >= size (not an
 * error). For an archive opened by URL or unmapped each call is one range request
 * (or positioned read); buffer small reads. Partial reads of such a file are not
 * checked against the file's CRC. */
corfs_status corfs_file_read_at(const corfs_file *file, uint64_t offset, void *buf,
                                size_t buf_len, size_t *n_read);

/* Zero-copy access to a file of a memory-mapped archive (corfs_archive_open_mapped,
 * or an archive of corfs_collection_open_mapped):
 * *data points into the archive's mapping and stays valid until `file` is closed (closing
 * the archive handle does not end it). When *len is 0, *data must not be
 * dereferenced. CORFS_UNSUPPORTED for a file of an archive opened by URL or unmapped. */
corfs_status corfs_file_data(const corfs_file *file, const uint8_t **data, size_t *len);

/* ---- Directory listings ------------------------------------------------------ */

/* Starts listing the immediate children of directory `dir` ("" = root): its files,
 * then its subdirectories, each group in the archive's key order (by name bytes).
 * Memory stays bounded for directories of any size.
 * `kinds`: CORFS_LIST_FILES, CORFS_LIST_DIRS or CORFS_LIST_ALL. Asking for one kind
 * reads only that part of the index.
 * Resuming: with after_kind = CORFS_KIND_FILE or CORFS_KIND_DIR, the listing starts
 * right after the entry `after` of that kind, as returned by an earlier listing of
 * the same directory (the entry need not still be known to exist). An empty `after`
 * makes the first corfs_dir_next fail with CORFS_INVALID_ARGUMENT. With
 * CORFS_KIND_NONE, `after` is ignored and may be NULL.
 * CORFS_NOT_FOUND if `dir` is not a directory: a file, nothing, or not a valid path
 * (spec/format.md 6.5: a listing of a missing directory fails rather than being empty,
 * so that a mistyped path is noticed). */
corfs_status corfs_dir_open(const corfs_archive *archive, const char *dir, size_t dir_len,
                            int32_t kinds, const char *after, size_t after_len,
                            int32_t after_kind, corfs_dir **out);

/* The next entry: *kind = CORFS_KIND_FILE or CORFS_KIND_DIR, *name / *name_len its
 * name (as stored: in ASCII lower case in a case-insensitive archive;
 * (*name)[*name_len] is NUL), *size the file length
 * (0 for a directory). At the end: CORFS_OK with *kind = CORFS_KIND_NONE, *name =
 * NULL, *name_len = 0. The name stays valid until the next corfs_dir_next or
 * corfs_dir_close on this iterator. `kind` is required; the other outputs may be NULL. */
corfs_status corfs_dir_next(corfs_dir *dir, int32_t *kind, const char **name,
                            size_t *name_len, uint64_t *size);

void corfs_dir_close(corfs_dir *dir);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* CORFS_H */
