/*
 * Uses every function of corfs.h against the archive built by tests/header.rs
 * (argv[1]) and a collection over parts of the same tree (argv[2]). Compiled as C99 and as C++17 and run by that test, which compares the
 * output. Valid C and C++ at once, so no designated initialisers or implicit
 * conversions from void *.
 */
#include "corfs.h"

#include <stdio.h>
#include <string.h>

static int failures = 0;

#define CHECK(cond)                                                       \
    do {                                                                  \
        if (!(cond)) {                                                    \
            printf("FAILED line %d: %s [%s]\n", __LINE__, #cond,          \
                   corfs_last_error());                                   \
            failures++;                                                   \
        }                                                                 \
    } while (0)

#define S(lit) lit, strlen(lit)

static void list(const corfs_archive *a, const char *dir, int32_t kinds) {
    corfs_dir *it = NULL;
    int32_t kind = -1;
    const char *name = NULL;
    size_t len = 0;
    uint64_t size = 0;
    CHECK(corfs_dir_open(a, dir, strlen(dir), kinds, NULL, 0, CORFS_KIND_NONE, &it) ==
          CORFS_OK);
    for (;;) {
        CHECK(corfs_dir_next(it, &kind, &name, &len, &size) == CORFS_OK);
        if (kind != CORFS_KIND_FILE && kind != CORFS_KIND_DIR) {
            break;
        }
        CHECK(name != NULL && name[len] == '\0' && strlen(name) == len);
        printf("%c %.*s %llu\n", kind == CORFS_KIND_FILE ? 'F' : 'D', (int)len, name,
               (unsigned long long)size);
    }
    CHECK(kind == CORFS_KIND_NONE && name == NULL && len == 0);
    corfs_dir_close(it);
}

int main(int argc, char **argv) {
    corfs_archive *a = NULL;
    corfs_archive *missing = NULL;
    corfs_file *f = NULL;
    corfs_file *none = NULL;
    corfs_dir *it = NULL;
    uint64_t files = 0, archive_size = 0, size = 0;
    int32_t ci = -1, kind = -1;
    char buf[16];
    size_t n = 99;
    const uint8_t *data = NULL;
    size_t data_len = 0;
    const char *name = NULL;
    size_t name_len = 0;

    if (argc != 3) {
        printf("usage: smoke ARCHIVE MANIFEST\n");
        return 2;
    }
    CHECK(corfs_abi_version() == CORFS_ABI_VERSION);
    CHECK(corfs_last_error() != NULL);

    CHECK(corfs_archive_open_mapped(argv[1], strlen(argv[1]), &a) == CORFS_OK);
    if (a == NULL) {
        return 1;
    }
    CHECK(corfs_archive_info(a, &files, &archive_size, &ci) == CORFS_OK);
    printf("files %llu ci %d\n", (unsigned long long)files, (int)ci);
    CHECK(archive_size > 64);
    CHECK(corfs_archive_info(a, NULL, NULL, NULL) == CORFS_OK);

    CHECK(corfs_stat(a, S("a.txt"), &kind, &size) == CORFS_OK);
    CHECK(kind == CORFS_KIND_FILE && size == 5);
    CHECK(corfs_stat(a, S("dir"), &kind, &size) == CORFS_OK);
    CHECK(kind == CORFS_KIND_DIR && size == 0);
    CHECK(corfs_stat(a, "", 0, &kind, NULL) == CORFS_OK);
    CHECK(kind == CORFS_KIND_DIR);
    CHECK(corfs_stat(a, S("nope"), &kind, &size) == CORFS_NOT_FOUND);
    CHECK(strcmp(corfs_last_error(), "") == 0);
    CHECK(corfs_stat(a, "\xff", 1, &kind, &size) == CORFS_INVALID_ARGUMENT);
    CHECK(strlen(corfs_last_error()) > 0);
    CHECK(corfs_stat(NULL, S("a.txt"), NULL, NULL) == CORFS_INVALID_ARGUMENT);

    list(a, "", CORFS_LIST_ALL);
    list(a, "dir", CORFS_LIST_FILES);
    list(a, "dir", CORFS_LIST_DIRS);

    /* Resume after the file "a.txt": the rest of the root. */
    CHECK(corfs_dir_open(a, "", 0, CORFS_LIST_ALL, S("a.txt"), CORFS_KIND_FILE, &it) ==
          CORFS_OK);
    CHECK(corfs_dir_next(it, &kind, &name, &name_len, NULL) == CORFS_OK);
    printf("after a.txt: %.*s\n", (int)name_len, name);
    corfs_dir_close(it);
    CHECK(corfs_dir_open(a, S("a.txt"), CORFS_LIST_ALL, NULL, 0, 0, &it) ==
          CORFS_NOT_FOUND);
    CHECK(it == NULL);

    CHECK(corfs_file_open(a, S("a.txt"), &f) == CORFS_OK);
    CHECK(corfs_file_size(f, &size) == CORFS_OK && size == 5);
    CHECK(corfs_file_read_at(f, 1, buf, 3, &n) == CORFS_OK && n == 3);
    CHECK(memcmp(buf, "ell", 3) == 0);
    CHECK(corfs_file_read_at(f, 3, buf, sizeof buf, &n) == CORFS_OK && n == 2);
    CHECK(corfs_file_read_at(f, 99, buf, sizeof buf, &n) == CORFS_OK && n == 0);
    CHECK(corfs_file_read_at(f, 0, NULL, 4, &n) == CORFS_INVALID_ARGUMENT);
    CHECK(corfs_file_data(f, &data, &data_len) == CORFS_OK);
    CHECK(data_len == 5 && memcmp(data, "hello", 5) == 0);
    /* The file keeps the archive alive. */
    corfs_archive_close(a);
    a = NULL;
    CHECK(memcmp(data, "hello", 5) == 0);
    CHECK(corfs_file_read_at(f, 0, buf, 5, &n) == CORFS_OK && n == 5);
    corfs_file_close(f);

    CHECK(corfs_archive_open_mapped(S("missing.corfs"), &missing) == CORFS_NOT_FOUND);
    CHECK(missing == NULL);
    CHECK(strlen(corfs_last_error()) > 0);

    /* The same archive read without a mapping: same answers, no zero-copy access. */
    CHECK(corfs_archive_open_unmapped(argv[1], strlen(argv[1]), &a) == CORFS_OK);
    CHECK(corfs_stat(a, S("dir"), &kind, &size) == CORFS_OK && kind == CORFS_KIND_DIR);
    CHECK(corfs_file_open(a, S("a.txt"), &f) == CORFS_OK);
    CHECK(corfs_file_read_at(f, 1, buf, 3, &n) == CORFS_OK && n == 3);
    CHECK(memcmp(buf, "ell", 3) == 0);
    CHECK(corfs_file_data(f, &data, &data_len) == CORFS_UNSUPPORTED);
    corfs_file_close(f);
    corfs_archive_close(a);
    a = NULL;
    CHECK(corfs_archive_open_unmapped(S("missing.corfs"), &missing) == CORFS_NOT_FOUND);
    CHECK(missing == NULL);
    CHECK(corfs_file_open(NULL, S("a.txt"), &none) == CORFS_INVALID_ARGUMENT);
    CHECK(none == NULL);

    /* A collection: the same functions; each archive answers below its rows, and what no row
     * covers is not there. */
    CHECK(corfs_collection_open_mapped(argv[2], strlen(argv[2]), &a) == CORFS_OK);
    CHECK(corfs_archive_info(a, &files, &archive_size, &ci) == CORFS_OK);
    CHECK(files == CORFS_UNKNOWN && archive_size == CORFS_UNKNOWN && ci == 0);
    list(a, "", CORFS_LIST_DIRS);
    CHECK(corfs_stat(a, S("dir/b.txt"), &kind, &size) == CORFS_OK && size == 3);
    CHECK(corfs_stat(a, S("a.txt"), &kind, &size) == CORFS_NOT_FOUND);
    CHECK(corfs_stat(a, S("extra/none"), &kind, &size) == CORFS_NOT_FOUND);
    CHECK(corfs_file_open(a, S("extra/x.txt"), &f) == CORFS_OK);
    CHECK(corfs_file_data(f, &data, &data_len) == CORFS_OK);
    CHECK(data_len == 2 && memcmp(data, "xx", 2) == 0);
    corfs_file_close(f);
    corfs_archive_close(a);
    CHECK(corfs_collection_open_unmapped(argv[2], strlen(argv[2]), &a) == CORFS_OK);
    CHECK(corfs_file_open(a, S("extra/x.txt"), &f) == CORFS_OK);
    CHECK(corfs_file_read_at(f, 0, buf, sizeof buf, &n) == CORFS_OK && n == 2);
    CHECK(corfs_file_data(f, &data, &data_len) == CORFS_UNSUPPORTED);
    corfs_file_close(f);
    corfs_archive_close(a);
    a = NULL;
    CHECK(corfs_collection_open_mapped(S("missing.corfs.json"), &missing) == CORFS_NOT_FOUND);
    CHECK(missing == NULL);
    printf("collection ok\n");

    corfs_archive_close(NULL);
    corfs_file_close(NULL);
    corfs_dir_close(NULL);

    puts(failures == 0 ? "ok" : "FAILED");
    return failures == 0 ? 0 : 1;
}
